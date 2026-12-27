use anyhow::{Context as _, Result};
use fs::Fs;

use gpui::{
    AnyView, App, AsyncApp, Context, DragMoveEvent, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, ManagedView, MouseButton, ObjectFit, Pixels, Render, Subscription, Task, TaskExt,
    WeakEntity, Window, WindowBounds, WindowHandle, WindowId, actions, deferred, img, point, px,
};
use project::Project;
pub use project::ProjectGroupKey;
use remote::RemoteConnectionOptions;
use settings::Settings;
pub use settings::SidebarSide;
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use ui::prelude::*;
use util::ResultExt;
use util::path_list::PathList;
use uuid::Uuid;
use zed_actions::agents_sidebar::ToggleThreadSwitcher;

use agent_settings::AgentSettings;
use settings::SidebarDockPosition;
use ui::{ContextMenu, right_click_menu};

const SIDEBAR_RESIZE_HANDLE_SIZE: Pixels = px(6.0);

use crate::open_remote_project_with_existing_connection;
use crate::{
    CloseIntent, CloseWindow, DockPosition, Event as WorkspaceEvent, Item, ModalView, OpenMode,
    Panel, Workspace, WorkspaceId, client_side_decorations,
    persistence::model::{
        MultiWorkspaceState, SerializedProjectGroup, SerializedProjectWindow,
        SerializedProjectWindowBounds,
    },
};

actions!(
    multi_workspace,
    [
        /// Toggles the workspace switcher sidebar.
        ToggleWorkspaceSidebar,
        /// Closes the workspace sidebar.
        CloseWorkspaceSidebar,
        /// Moves focus to or from the workspace sidebar without closing it.
        FocusWorkspaceSidebar,
        /// Activates the next project in the sidebar.
        NextProject,
        /// Activates the previous project in the sidebar.
        PreviousProject,
        /// Moves the active project up in the sidebar.
        MoveProjectUp,
        /// Moves the active project down in the sidebar.
        MoveProjectDown,
        /// Activates the next thread in sidebar order.
        NextThread,
        /// Activates the previous thread in sidebar order.
        PreviousThread,
        /// Creates a new thread in the current workspace.
        NewThread,
        /// Moves the active project to a new window.
        MoveProjectToNewWindow,
    ]
);

#[derive(Default)]
pub struct SidebarRenderState {
    pub open: bool,
    pub side: SidebarSide,
}

pub fn sidebar_side_context_menu(
    id: impl Into<ElementId>,
    cx: &App,
) -> ui::RightClickMenu<ContextMenu> {
    let current_position = AgentSettings::get_global(cx).sidebar_side;
    right_click_menu(id).menu(move |window, cx| {
        let fs = <dyn fs::Fs>::global(cx);
        ContextMenu::build(window, cx, move |mut menu, _, _cx| {
            let positions: [(SidebarDockPosition, &str); 2] = [
                (SidebarDockPosition::Left, "Left"),
                (SidebarDockPosition::Right, "Right"),
            ];
            for (position, label) in positions {
                let fs = fs.clone();
                menu = menu.toggleable_entry(
                    label,
                    position == current_position,
                    IconPosition::Start,
                    None,
                    move |_window, cx| {
                        let side = match position {
                            SidebarDockPosition::Left => "left",
                            SidebarDockPosition::Right => "right",
                        };
                        telemetry::event!("Sidebar Side Changed", side = side);
                        settings::update_settings_file(fs.clone(), cx, move |settings, _cx| {
                            settings
                                .agent
                                .get_or_insert_default()
                                .set_sidebar_side(position);
                        });
                    },
                );
            }
            menu
        })
    })
}

pub enum MultiWorkspaceEvent {
    ActiveWorkspaceChanged {
        source_workspace: Option<WeakEntity<Workspace>>,
    },
    WorkspaceAdded(Entity<Workspace>),
    WorkspaceRemoved(EntityId),
    ProjectGroupsChanged,
}

pub enum SidebarEvent {
    SerializeNeeded,
}

pub trait Sidebar: Focusable + Render + EventEmitter<SidebarEvent> + Sized {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>);
    fn has_notifications(&self, cx: &App) -> bool;
    fn side(&self, _cx: &App) -> SidebarSide;

    fn is_threads_list_view_active(&self) -> bool {
        true
    }
    /// Makes focus reset back to the search editor upon toggling the sidebar from outside
    fn prepare_for_focus(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    /// Opens or cycles the thread switcher popup.
    fn toggle_thread_switcher(
        &mut self,
        _select_last: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Activates the next or previous project.
    fn cycle_project(&mut self, _forward: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Activates the next or previous thread in sidebar order.
    fn cycle_thread(&mut self, _forward: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Return an opaque JSON blob of sidebar-specific state to persist.
    fn serialized_state(&self, _cx: &App) -> Option<String> {
        None
    }

    /// Restore sidebar state from a previously-serialized blob.
    fn restore_serialized_state(
        &mut self,
        _state: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

pub trait SidebarHandle: 'static + Send + Sync {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&self, width: Option<Pixels>, cx: &mut App);
    fn focus_handle(&self, cx: &App) -> FocusHandle;
    fn focus(&self, window: &mut Window, cx: &mut App);
    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App);
    fn has_notifications(&self, cx: &App) -> bool;
    fn to_any(&self) -> AnyView;
    fn entity_id(&self) -> EntityId;
    fn toggle_thread_switcher(&self, select_last: bool, window: &mut Window, cx: &mut App);
    fn cycle_project(&self, forward: bool, window: &mut Window, cx: &mut App);
    fn cycle_thread(&self, forward: bool, window: &mut Window, cx: &mut App);

    fn is_threads_list_view_active(&self, cx: &App) -> bool;

    fn side(&self, cx: &App) -> SidebarSide;
    fn serialized_state(&self, cx: &App) -> Option<String>;
    fn restore_serialized_state(&self, state: &str, window: &mut Window, cx: &mut App);
}

#[derive(Clone)]
pub struct DraggedSidebar;

impl Render for DraggedSidebar {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl<T: Sidebar> SidebarHandle for Entity<T> {
    fn width(&self, cx: &App) -> Pixels {
        self.read(cx).width(cx)
    }

    fn set_width(&self, width: Option<Pixels>, cx: &mut App) {
        self.update(cx, |this, cx| this.set_width(width, cx))
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        let handle = self.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.prepare_for_focus(window, cx));
    }

    fn has_notifications(&self, cx: &App) -> bool {
        self.read(cx).has_notifications(cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn entity_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn toggle_thread_switcher(&self, select_last: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.toggle_thread_switcher(select_last, window, cx);
            });
        });
    }

    fn cycle_project(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.cycle_project(forward, window, cx);
            });
        });
    }

    fn cycle_thread(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.cycle_thread(forward, window, cx);
            });
        });
    }

    fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.read(cx).is_threads_list_view_active()
    }

    fn side(&self, cx: &App) -> SidebarSide {
        self.read(cx).side(cx)
    }

    fn serialized_state(&self, cx: &App) -> Option<String> {
        self.read(cx).serialized_state(cx)
    }

    fn restore_serialized_state(&self, state: &str, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| {
            this.restore_serialized_state(state, window, cx)
        })
    }
}

#[derive(Clone)]
pub struct ProjectGroup {
    pub key: ProjectGroupKey,
    pub workspaces: Vec<Entity<Workspace>>,
    pub expanded: bool,
}

pub struct SerializedProjectGroupState {
    pub key: ProjectGroupKey,
    pub expanded: bool,
}

#[derive(Clone)]
pub struct ProjectGroupState {
    pub key: ProjectGroupKey,
    pub expanded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RemovalIntent {
    KeepProject,
    CloseProject,
}

/// One row per workspace held by this window. The displayed workspace is
/// always one of these rows. `pinned` records whether the workspace survives
/// being navigated away from; `activated_at` records when it was last
/// displayed.
struct HeldWorkspace {
    workspace: Entity<Workspace>,
    pinned: bool,
    activated_at: Option<u64>,
}

pub struct MultiWorkspace {
    window_id: WindowId,
    held: Vec<HeldWorkspace>,
    project_groups: Vec<ProjectGroupState>,
    /// Source of truth for which workspace is presented in this window, shared
    /// with each member `Workspace` so they can tell whether they own the
    /// platform window's title and edited indicator. This only exists to prevent
    /// Workspaces from having to read their parent MultiWorkspace to check
    /// chrome ownership, as that might cause a double lease. Kept in sync with
    /// `active_workspace`.
    active_workspace_id: Rc<Cell<EntityId>>,
    sidebar: Option<Box<dyn SidebarHandle>>,
    sidebar_open: bool,
    sidebar_overlay: Option<AnyView>,
    pending_removal_tasks: Vec<Task<()>>,
    _serialize_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    previous_focus_handle: Option<FocusHandle>,
    /// OTerminal: extra windows owned by this window's project groups. They
    /// are shown while their group is the displayed one and hidden (never
    /// closed) otherwise.
    project_windows: Vec<ProjectWindow>,
    /// OTerminal: project windows restored from the last session, opened the
    /// next time their project group is displayed.
    pending_project_windows: Vec<SerializedProjectWindow>,
    /// OTerminal: set when this window is itself a project window.
    project_window_owner: Option<ProjectWindowOwner>,
    /// OTerminal: whether `project_window_owner` is set, shared with each
    /// member `Workspace` for the same reason as `active_workspace_id`: they
    /// lay themselves out differently in a project window and must not read
    /// their parent `MultiWorkspace` to find out.
    in_project_window: Rc<Cell<bool>>,
    /// OTerminal: when the last project window was opened on request.
    last_opened_project_window: Option<(std::time::Instant, WindowHandle<MultiWorkspace>)>,
}

/// Requests to open a project window this close together open one window.
const PROJECT_WINDOW_OPEN_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(800);

/// Last known placement of a project window: its bounds and display.
type ProjectWindowPlacement = Rc<Cell<Option<(WindowBounds, Option<Uuid>)>>>;

/// OTerminal: an extra OS window that belongs to one project group of its
/// owning window. Its workspace shares the group's [`Project`], so buffers,
/// language servers and worktrees are shared while panes, docks and terminals
/// are its own.
struct ProjectWindow {
    window: WindowHandle<MultiWorkspace>,
    project: WeakEntity<Project>,
    workspace: WeakEntity<Workspace>,
    placement: ProjectWindowPlacement,
}

/// OTerminal: the window (and workspace) a project window belongs to.
pub struct ProjectWindowOwner {
    window: WindowHandle<MultiWorkspace>,
    /// The workspace the project window was opened with. Showing any other
    /// workspace in it (e.g. opening another folder there) turns it into a
    /// regular window.
    workspace_id: EntityId,
}

impl ProjectWindowOwner {
    pub fn window(&self) -> WindowHandle<MultiWorkspace> {
        self.window
    }
}

impl EventEmitter<MultiWorkspaceEvent> for MultiWorkspace {}

impl MultiWorkspace {
    pub fn sidebar_side(&self, cx: &App) -> SidebarSide {
        self.sidebar
            .as_ref()
            .map_or(SidebarSide::Left, |s| s.side(cx))
    }

    pub fn sidebar_render_state(&self, cx: &App) -> SidebarRenderState {
        SidebarRenderState {
            open: self.sidebar_open() && self.sidebar.is_some() && self.multi_workspace_enabled(cx),
            side: self.sidebar_side(cx),
        }
    }

    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let release_subscription = cx.on_release(|this: &mut MultiWorkspace, cx| {
            if let Some(task) = this._serialize_task.take() {
                task.detach();
            }
            for task in std::mem::take(&mut this.pending_removal_tasks) {
                task.detach();
            }
            // Project windows normally close with their owner. Should the
            // owner go away some other way, never leave them hidden and
            // unreachable: turn them into regular, visible windows.
            let orphans: Vec<_> = this
                .project_windows
                .drain(..)
                .map(|project_window| project_window.window)
                .collect();
            if !orphans.is_empty() {
                cx.defer(move |cx| {
                    for orphan in orphans {
                        orphan
                            .update(cx, |multi_workspace, window, cx| {
                                multi_workspace.set_project_window_owner(None);
                                window.set_window_hidden(false);
                                cx.notify();
                            })
                            .ok();
                    }
                });
            }
        });
        // OTerminal: project tabs keep every workspace of a window alive, so
        // unlike upstream Zed there is no settings observer here that collapses
        // the window back to a single workspace when AI features are disabled.
        Self::subscribe_to_workspace(&workspace, window, cx);
        let weak_self = cx.weak_entity();
        let active_workspace_id = Rc::new(Cell::new(workspace.entity_id()));
        let in_project_window = Rc::new(Cell::new(false));
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(
                weak_self,
                active_workspace_id.clone(),
                in_project_window.clone(),
                cx,
            );
        });
        Self {
            window_id: window.window_handle().window_id(),
            held: vec![HeldWorkspace {
                workspace,
                pinned: false,
                activated_at: Some(0),
            }],
            project_groups: Vec::new(),
            active_workspace_id,
            sidebar: None,
            sidebar_open: false,
            sidebar_overlay: None,
            pending_removal_tasks: Vec::new(),
            _serialize_task: None,
            _subscriptions: vec![release_subscription],
            previous_focus_handle: None,
            project_windows: Vec::new(),
            pending_project_windows: Vec::new(),
            project_window_owner: None,
            in_project_window,
            last_opened_project_window: None,
        }
    }

    pub fn register_sidebar<T: Sidebar>(&mut self, sidebar: Entity<T>, cx: &mut Context<Self>) {
        self._subscriptions
            .push(cx.observe(&sidebar, |_this, _, cx| {
                cx.notify();
            }));
        self._subscriptions
            .push(cx.subscribe(&sidebar, |this, _, event, cx| match event {
                SidebarEvent::SerializeNeeded => {
                    this.serialize(cx);
                }
            }));
        self.sidebar = Some(Box::new(sidebar));
    }

    pub fn sidebar(&self) -> Option<&dyn SidebarHandle> {
        self.sidebar.as_deref()
    }

    pub fn set_sidebar_overlay(&mut self, overlay: Option<AnyView>, cx: &mut Context<Self>) {
        self.sidebar_overlay = overlay;
        cx.notify();
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    pub fn sidebar_has_notifications(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.has_notifications(cx))
    }

    pub fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.is_threads_list_view_active(cx))
    }

    /// Whether this window holds several workspaces (OTerminal project tabs).
    ///
    /// Upstream Zed ties this to the AI settings. OTerminal always enables it:
    /// every project opened in a window becomes a tab whose workspace stays
    /// alive (terminals, unsaved buffers, layout, scroll) while another tab
    /// is shown.
    pub fn multi_workspace_enabled(&self, _cx: &App) -> bool {
        true
    }

    /// Whether a workspace sidebar (the agent threads sidebar) is registered.
    /// OTerminal does not register one, so the sidebar actions are no-ops.
    pub fn has_sidebar(&self) -> bool {
        self.sidebar.is_some()
    }

    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) || self.sidebar.is_none() {
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        } else {
            self.previous_focus_handle = window.focused(cx);
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn close_sidebar_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) {
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        }
    }

    pub fn focus_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) || self.sidebar.is_none() {
            return;
        }

        if self.sidebar_open() {
            let sidebar_is_focused = self
                .sidebar
                .as_ref()
                .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));

            if sidebar_is_focused {
                self.restore_previous_focus(false, window, cx);
            } else {
                self.previous_focus_handle = window.focused(cx);
                if let Some(sidebar) = &self.sidebar {
                    sidebar.prepare_for_focus(window, cx);
                    sidebar.focus(window, cx);
                }
            }
        } else {
            self.previous_focus_handle = window.focused(cx);
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn open_sidebar(&mut self, cx: &mut Context<Self>) {
        let side = match self.sidebar_side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Sidebar Toggled", action = "open", side = side);
        self.apply_open_sidebar(cx);
    }

    /// Restores the sidebar to open state from persisted session data without
    /// firing a telemetry event, since this is not a user-initiated action.
    pub(crate) fn restore_open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.apply_open_sidebar(cx);
    }

    fn apply_open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        self.retain_active_workspace(cx);
        let sidebar_focus_handle = self.sidebar.as_ref().map(|s| s.focus_handle(cx));
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            workspace.update(cx, |workspace, _cx| {
                workspace.set_sidebar_focus_handle(sidebar_focus_handle.clone());
            });
        }
        self.serialize(cx);
        cx.notify();
    }

    pub fn close_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side = match self.sidebar_side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Sidebar Toggled", action = "close", side = side);
        self.sidebar_open = false;
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            workspace.update(cx, |workspace, _cx| {
                workspace.set_sidebar_focus_handle(None);
            });
        }
        let sidebar_has_focus = self
            .sidebar
            .as_ref()
            .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));
        if sidebar_has_focus {
            self.restore_previous_focus(true, window, cx);
        } else {
            self.previous_focus_handle.take();
        }
        self.serialize(cx);
        cx.notify();
    }

    fn restore_previous_focus(&mut self, clear: bool, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = if clear {
            self.previous_focus_handle.take()
        } else {
            self.previous_focus_handle.clone()
        };

        if let Some(previous_focus) = focus_handle {
            previous_focus.focus(window, cx);
        } else {
            let pane = self.workspace().read(cx).active_pane().clone();
            window.focus(&pane.read(cx).focus_handle(cx), cx);
        }
    }

    pub fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        let Some(window_handle) = window.window_handle().downcast::<Self>() else {
            log::error!("cannot close a window whose root is not a MultiWorkspace");
            return;
        };
        // OTerminal: a window takes its project windows (shown or hidden) with
        // it, so the app never lingers with only hidden windows left.
        let project_windows = self.live_project_windows(cx);
        log::info!(
            "closing window {:?}{}",
            self.window_id,
            match (self.project_window_owner.is_some(), project_windows.len()) {
                (true, _) => " (a project window)".to_string(),
                (false, 0) => String::new(),
                (false, count) => format!(" and its {count} project windows"),
            }
        );
        cx.spawn(async move |_, cx| {
            for project_window in &project_windows {
                if !crate::prepare_window_to_close(*project_window, CloseIntent::CloseWindow, cx)
                    .await
                    .context("preparing a project window to close")?
                {
                    return anyhow::Ok(());
                }
            }

            if !crate::prepare_window_to_close(window_handle, CloseIntent::CloseWindow, cx)
                .await
                .context("preparing the window to close")?
            {
                return anyhow::Ok(());
            }

            crate::flush_windows_serialization(&[window_handle], cx).await;

            for project_window in project_windows {
                project_window
                    .update(cx, |_, window, _cx| window.remove_window())
                    .log_err();
            }

            window_handle
                .update(cx, |_, window, _cx| {
                    window.remove_window();
                })
                .context("removing the closed window")?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn subscribe_to_workspace(
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        cx.subscribe_in(&project, window, {
            let workspace = workspace.downgrade();
            move |this, _project, event, _window, cx| match event {
                project::Event::WorktreePathsChanged { old_worktree_paths } => {
                    if let Some(workspace) = workspace.upgrade() {
                        let host = workspace
                            .read(cx)
                            .project()
                            .read(cx)
                            .remote_connection_options(cx);
                        let old_key =
                            ProjectGroupKey::from_worktree_paths(old_worktree_paths, host);
                        this.handle_project_group_key_change(&workspace, &old_key, cx);
                    }
                }
                _ => {}
            }
        })
        .detach();

        cx.subscribe_in(workspace, window, |this, workspace, event, window, cx| {
            if let WorkspaceEvent::Activate = event {
                this.activate(workspace.clone(), None, window, cx);
            }
        })
        .detach();
    }

    fn handle_project_group_key_change(
        &mut self,
        workspace: &Entity<Workspace>,
        old_key: &ProjectGroupKey,
        cx: &mut Context<Self>,
    ) {
        if !self.is_workspace_retained(workspace) {
            return;
        }

        let new_key = workspace.read(cx).project_group_key(cx);
        if new_key.path_list().paths().is_empty() {
            return;
        }

        // The Project already emitted WorktreePathsChanged which the
        // sidebar handles for thread migration.
        self.rekey_project_group(old_key, &new_key, cx);
        self.serialize(cx);
        cx.notify();
    }

    fn held_index(&self, workspace: &Entity<Workspace>) -> Option<usize> {
        self.held
            .iter()
            .position(|held| held.workspace == *workspace)
    }

    pub fn is_workspace_retained(&self, workspace: &Entity<Workspace>) -> bool {
        self.held
            .iter()
            .any(|held| held.pinned && held.workspace == *workspace)
    }

    pub fn active_workspace_is_retained(&self) -> bool {
        self.held[self.displayed_index()].pinned
    }

    /// The displayed workspace is the most recently activated row.
    fn displayed_index(&self) -> usize {
        self.held
            .iter()
            .enumerate()
            .max_by_key(|(_, held)| held.activated_at)
            .expect("a window always holds at least one workspace")
            .0
    }

    /// Ensures a project group exists for `key`, creating one if needed.
    fn ensure_project_group_state(&mut self, key: ProjectGroupKey) {
        if key.path_list().paths().is_empty() {
            return;
        }

        if self.project_groups.iter().any(|group| group.key == key) {
            return;
        }

        self.project_groups.insert(
            0,
            ProjectGroupState {
                key,
                expanded: true,
            },
        );
    }

    /// Transitions a project group from `old_key` to `new_key`.
    ///
    /// On collision (both keys have groups), the active workspace's
    /// Re-keys a project group from `old_key` to `new_key`, handling
    /// collisions. When two groups collide, the active workspace's
    /// group always wins. Otherwise the old key's state is preserved
    /// — it represents the group the user or system just acted on.
    /// The losing group is removed, and the winner is re-keyed in
    /// place to preserve sidebar order.
    fn rekey_project_group(
        &mut self,
        old_key: &ProjectGroupKey,
        new_key: &ProjectGroupKey,
        cx: &App,
    ) {
        if old_key == new_key {
            return;
        }

        if new_key.path_list().paths().is_empty() {
            return;
        }

        let old_key_exists = self.project_groups.iter().any(|g| g.key == *old_key);
        let new_key_exists = self.project_groups.iter().any(|g| g.key == *new_key);

        if !old_key_exists {
            self.ensure_project_group_state(new_key.clone());
            return;
        }

        if new_key_exists {
            let active_key = self.workspace().read(cx).project_group_key(cx);
            if active_key == *new_key {
                self.project_groups.retain(|g| g.key != *old_key);
            } else {
                self.project_groups.retain(|g| g.key != *new_key);
                if let Some(group) = self.project_groups.iter_mut().find(|g| g.key == *old_key) {
                    group.key = new_key.clone();
                }
            }
        } else {
            if let Some(group) = self.project_groups.iter_mut().find(|g| g.key == *old_key) {
                group.key = new_key.clone();
            }
        }

        // If another retained workspace still has the old key (e.g. a
        // linked worktree workspace), re-create the old group so it
        // remains reachable in the sidebar.
        let other_workspace_needs_old_key = self
            .held
            .iter()
            .any(|held| held.pinned && held.workspace.read(cx).project_group_key(cx) == *old_key);
        if other_workspace_needs_old_key {
            self.ensure_project_group_state(old_key.clone());
        }
    }

    /// Ensures `workspace` has a row in `held`, registering it on first
    /// insert, and returns the row's index.
    fn hold(
        &mut self,
        workspace: Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(index) = self.held_index(&workspace) {
            return index;
        }
        self.register_workspace(&workspace, window, cx);
        self.held.push(HeldWorkspace {
            workspace,
            pinned: false,
            activated_at: None,
        });
        self.held.len() - 1
    }

    /// Pins the row so the workspace survives navigating away, recording
    /// `group` as the project group it was pinned under. No-op if already
    /// pinned.
    fn pin(&mut self, index: usize, group: ProjectGroupKey, cx: &mut Context<Self>) {
        if self.held[index].pinned {
            return;
        }
        self.held[index].pinned = true;
        self.ensure_project_group_state(group);
        cx.emit(MultiWorkspaceEvent::WorkspaceAdded(
            self.held[index].workspace.clone(),
        ));
    }

    pub(crate) fn activate_provisional_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        provisional_key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.hold(workspace.clone(), window, cx);
        self.pin(index, provisional_key, cx);
        self.activate(workspace, None, window, cx);
    }

    fn register_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        Self::subscribe_to_workspace(workspace, window, cx);
        let weak_self = cx.weak_entity();
        let active_workspace_id = self.active_workspace_id.clone();
        let in_project_window = self.in_project_window.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(weak_self, active_workspace_id, in_project_window, cx);
        });

        let entity = cx.entity();
        cx.defer({
            let workspace = workspace.clone();
            move |cx| {
                entity.update(cx, |this, cx| {
                    this.sync_sidebar_to_workspace(&workspace, cx);
                })
            }
        });
    }

    pub fn project_group_key_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> ProjectGroupKey {
        workspace.read(cx).project_group_key(cx)
    }

    pub fn restore_project_groups(
        &mut self,
        groups: Vec<SerializedProjectGroupState>,
        _cx: &mut Context<Self>,
    ) {
        let mut restored: Vec<ProjectGroupState> = Vec::new();
        for SerializedProjectGroupState { key, expanded } in groups {
            if key.path_list().paths().is_empty() {
                continue;
            }
            if restored.iter().any(|group| group.key == key) {
                continue;
            }
            restored.push(ProjectGroupState { key, expanded });
        }
        for existing in std::mem::take(&mut self.project_groups) {
            if !restored.iter().any(|group| group.key == existing.key) {
                restored.push(existing);
            }
        }
        self.project_groups = restored;
    }

    pub fn project_group_keys(&self) -> Vec<ProjectGroupKey> {
        self.project_groups
            .iter()
            .map(|group| group.key.clone())
            .collect()
    }

    pub fn project_groups(&self, cx: &App) -> Vec<ProjectGroup> {
        self.project_groups
            .iter()
            .map(|group| ProjectGroup {
                key: group.key.clone(),
                workspaces: self.workspaces_for_project_group(&group.key, cx),
                expanded: group.expanded,
            })
            .collect()
    }

    pub fn last_active_workspace_for_group(
        &self,
        key: &ProjectGroupKey,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.workspace.read(cx).project_group_key(cx) == *key)
            .filter_map(|held| Some((held.activated_at?, &held.workspace)))
            .max_by_key(|(activated_at, _)| *activated_at)
            .map(|(_, workspace)| workspace.clone())
    }

    pub fn group_state_by_key(&self, key: &ProjectGroupKey) -> Option<&ProjectGroupState> {
        self.project_groups.iter().find(|group| group.key == *key)
    }

    pub fn group_state_by_key_mut(
        &mut self,
        key: &ProjectGroupKey,
    ) -> Option<&mut ProjectGroupState> {
        self.project_groups
            .iter_mut()
            .find(|group| group.key == *key)
    }

    pub fn set_all_groups_expanded(&mut self, expanded: bool) {
        for group in &mut self.project_groups {
            group.expanded = expanded;
        }
    }

    pub fn move_project_group_up(&mut self, key: &ProjectGroupKey, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        if index == 0 {
            return false;
        }
        self.project_groups.swap(index - 1, index);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    pub fn move_project_group_down(
        &mut self,
        key: &ProjectGroupKey,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        if index + 1 >= self.project_groups.len() {
            return false;
        }
        self.project_groups.swap(index, index + 1);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    /// Moves the project group identified by `key` to `index` (clamped to the
    /// valid range), e.g. when a project tab is dragged to a new position.
    pub fn move_project_group_to(
        &mut self,
        key: &ProjectGroupKey,
        index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(current) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        let target = index.min(self.project_groups.len().saturating_sub(1));
        if current == target {
            return false;
        }
        let group = self.project_groups.remove(current);
        self.project_groups.insert(target, group);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    /// Shows the project group identified by `key`.
    ///
    /// If one of its workspaces is already held by this window, it is shown
    /// exactly as it was left: hidden workspaces stay alive, so their running
    /// terminals, unsaved buffers, layout and scroll positions are intact.
    /// Otherwise a local workspace is created for the group's paths, restoring
    /// its serialized state from the workspace database.
    ///
    /// Returns `false` when the group could not be shown, which only happens
    /// for a remote group whose workspace is not loaded (connecting needs UI
    /// that lives outside this crate; see `find_or_create_workspace`).
    pub fn activate_project_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(workspace) = self.last_active_workspace_for_group(key, cx).or_else(|| {
            self.workspaces_for_project_group(key, cx)
                .into_iter()
                .next()
        }) {
            self.activate(workspace, None, window, cx);
            return true;
        }

        if key.host().is_some() || key.path_list().paths().is_empty() {
            return false;
        }

        self.find_or_create_local_workspace(
            key.path_list().clone(),
            Some(key.clone()),
            None,
            OpenMode::Activate,
            None,
            window,
            cx,
        )
        .detach_and_log_err(cx);
        true
    }

    /// Activates the next (or previous) project group, wrapping around.
    /// Remote groups whose workspace is not loaded are skipped.
    pub fn cycle_project_group(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.project_group_keys();
        let count = groups.len();
        if count == 0 {
            return;
        }
        let active_key = self.project_group_key_for_workspace(self.workspace(), cx);
        let start = groups.iter().position(|key| *key == active_key);
        for step in 1..=count {
            let index = match start {
                Some(start) if forward => (start + step) % count,
                Some(start) => (start + count * 2 - step) % count,
                None if forward => step - 1,
                None => count - step,
            };
            let key = &groups[index];
            if *key == active_key {
                return;
            }
            if self.activate_project_group(key, window, cx) {
                return;
            }
        }
    }

    pub fn workspaces_for_project_group(
        &self,
        key: &ProjectGroupKey,
        cx: &App,
    ) -> Vec<Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.pinned)
            .map(|held| held.workspace.clone())
            .filter(|workspace| workspace.read(cx).project_group_key(cx) == *key)
            .collect()
    }

    /// Closes the project group's workspaces (prompting to save) and removes
    /// the group. Its project windows are closed first; cancelling any of
    /// their prompts keeps the whole group open.
    pub fn remove_project_group(
        &mut self,
        group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        self.pending_project_windows
            .retain(|pending| ProjectGroupKey::from(pending.project_group.clone()) != *group_key);
        let project_windows = self.project_windows_for_group(group_key, cx);
        if project_windows.is_empty() {
            return self.remove_project_group_workspaces(group_key, window, cx);
        }

        let group_key = group_key.clone();
        cx.spawn_in(window, async move |this, cx| {
            if !close_project_windows(project_windows, cx).await? {
                return Ok(false);
            }
            this.update_in(cx, |this, window, cx| {
                this.remove_project_group_workspaces(&group_key, window, cx)
            })?
            .await
        })
    }

    fn remove_project_group_workspaces(
        &mut self,
        group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        // The active workspace can remain unpinned while the sidebar is
        // closed. Pin it first: this puts it in the removal set below, and
        // stops `activate` from pinning it while switching to the
        // replacement, which would recreate the project group row this
        // function just deleted.
        let active_workspace = self.workspace().clone();
        if active_workspace.read(cx).project_group_key(cx) == *group_key
            && !self.is_workspace_retained(&active_workspace)
        {
            let index = self.hold(active_workspace, window, cx);
            self.pin(index, group_key.clone(), cx);
        }

        let workspaces = self.workspaces_for_project_group(group_key, cx);

        let task = self.remove(workspaces, RemovalIntent::CloseProject, window, cx);

        self.project_groups.retain(|group| group.key != *group_key);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);

        task
    }

    /// Returns the nearest retained workspace outside the project group at
    /// `group_index`.
    ///
    /// Searches project groups by increasing distance, preferring the following
    /// group over the preceding group at equal distances. Within each group,
    /// prefers its last active workspace before falling back to any retained
    /// workspace. Workspaces in `excluded_workspaces` are ignored by both
    /// lookups.
    ///
    /// The `group_index` must identify a project group that is still present in
    /// [`Self::project_groups`].
    /// The keys of the other project groups, nearest first, preferring the
    /// following group over the preceding group at equal distances. Without an
    /// index, every group key in display order.
    fn neighbor_group_keys(&self, group_index: Option<usize>) -> Vec<ProjectGroupKey> {
        let Some(index) = group_index else {
            return self
                .project_groups
                .iter()
                .map(|group| group.key.clone())
                .collect();
        };

        (1..self.project_groups.len())
            .flat_map(|distance| [index.checked_add(distance), index.checked_sub(distance)])
            .flatten()
            .filter_map(|index| self.project_groups.get(index))
            .map(|group| group.key.clone())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn nearest_retained_workspace(
        &self,
        group_index: usize,
        excluded_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.neighbor_group_keys(Some(group_index))
            .into_iter()
            .find_map(|key| self.live_member_for_group(&key, excluded_workspaces, cx))
    }

    /// Goes through sqlite: serialize -> close -> open new window
    /// This avoids issues with pending tasks having the wrong window
    pub fn open_project_group_in_new_window(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let paths: Vec<PathBuf> = key.path_list().ordered_paths().cloned().collect();
        if paths.is_empty() {
            return Task::ready(Ok(()));
        }

        let app_state = self.workspace().read(cx).app_state().clone();

        let workspaces: Vec<_> = self.workspaces_for_project_group(key, cx);
        let mut serialization_tasks = Vec::new();
        for workspace in &workspaces {
            serialization_tasks.push(workspace.update(cx, |workspace, inner_cx| {
                workspace.flush_serialization(window, inner_cx)
            }));
        }

        let remove_task = self.remove_project_group(key, window, cx);

        cx.spawn(async move |_this, cx| {
            futures::future::join_all(serialization_tasks).await;

            let removed = remove_task.await?;
            if !removed {
                return Ok(());
            }

            cx.update(|cx| {
                Workspace::new_local(paths, app_state, None, None, None, OpenMode::NewWindow, cx)
            })
            .await?;

            Ok(())
        })
    }

    /// Finds an existing workspace whose root paths and host exactly match.
    pub fn workspace_for_paths(
        &self,
        path_list: &PathList,
        host: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        for workspace in self.workspaces() {
            let root_paths = PathList::new(&workspace.read(cx).root_paths(cx));
            let key = workspace.read(cx).project_group_key(cx);
            let host_matches = key.host().as_ref() == host;
            let paths_match = root_paths == *path_list;
            if host_matches && paths_match {
                return Some(workspace.clone());
            }
        }

        None
    }

    /// Finds an existing workspace whose paths match, or creates a new one.
    ///
    /// For local projects (`host` is `None`), this delegates to
    /// [`Self::find_or_create_local_workspace`]. For remote projects, it
    /// tries an exact path match and, if no existing workspace is found,
    /// calls `connect_remote` to establish a connection and creates a new
    /// remote workspace.
    ///
    /// The `connect_remote` closure is responsible for any user-facing
    /// connection UI (e.g. password prompts). It receives the connection
    /// options and should return a [`Task`] that resolves to the
    /// [`RemoteClient`] session, or `None` if the connection was
    /// cancelled.
    pub fn find_or_create_workspace(
        &mut self,
        paths: PathList,
        host: Option<RemoteConnectionOptions>,
        provisional_project_group_key: Option<ProjectGroupKey>,
        connect_remote: impl FnOnce(
            RemoteConnectionOptions,
            &mut Window,
            &mut Context<Self>,
        ) -> Task<Result<Option<Entity<remote::RemoteClient>>>>
        + 'static,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        if let Some(workspace) = self.workspace_for_paths(&paths, host.as_ref(), cx) {
            self.activate(workspace.clone(), source_workspace, window, cx);
            return Task::ready(Ok(workspace));
        }

        let Some(connection_options) = host else {
            return self.find_or_create_local_workspace(
                paths,
                provisional_project_group_key,
                init,
                open_mode,
                source_workspace,
                window,
                cx,
            );
        };

        let app_state = self.workspace().read(cx).app_state().clone();
        let window_handle = window.window_handle().downcast::<MultiWorkspace>();
        let connect_task = connect_remote(connection_options.clone(), window, cx);
        let paths_vec = paths.paths().to_vec();

        cx.spawn(async move |_this, cx| {
            let session = connect_task
                .await?
                .ok_or_else(|| anyhow::anyhow!("Remote connection was cancelled"))?;

            let new_project = cx.update(|cx| {
                Project::remote(
                    session,
                    app_state.client.clone(),
                    app_state.node_runtime.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    true,
                    cx,
                )
            });

            let effective_paths_vec =
                if let Some(project_group) = provisional_project_group_key.as_ref() {
                    let resolve_tasks = cx.update(|cx| {
                        let project = new_project.read(cx);
                        paths_vec
                            .iter()
                            .map(|path| project.resolve_abs_path(&path.to_string_lossy(), cx))
                            .collect::<Vec<_>>()
                    });
                    let resolved = futures::future::join_all(resolve_tasks).await;
                    // `resolve_abs_path` returns `None` for both "definitely
                    // absent" and transport errors (it swallows the error via
                    // `log_err`). This is a weaker guarantee than the local
                    // `Ok(None)` check, but it matches how the rest of the
                    // codebase consumes this API.
                    let all_paths_missing =
                        !paths_vec.is_empty() && resolved.iter().all(|resolved| resolved.is_none());

                    if all_paths_missing {
                        project_group.path_list().paths().to_vec()
                    } else {
                        paths_vec
                    }
                } else {
                    paths_vec
                };

            let window_handle =
                window_handle.ok_or_else(|| anyhow::anyhow!("Window is not a MultiWorkspace"))?;

            let (workspace, _items) = open_remote_project_with_existing_connection(
                connection_options,
                new_project,
                effective_paths_vec,
                app_state,
                window_handle,
                provisional_project_group_key,
                source_workspace,
                cx,
            )
            .await?;

            window_handle.update(cx, |multi_workspace, window, cx| {
                multi_workspace.add(workspace.clone(), window, cx);
                workspace
            })
        })
    }

    /// Finds an existing workspace in this multi-workspace whose paths match,
    /// or creates a new one (deserializing its saved state from the database).
    /// Never searches other windows or matches workspaces with a superset of
    /// the requested paths.
    pub fn find_or_create_local_workspace(
        &mut self,
        path_list: PathList,
        project_group: Option<ProjectGroupKey>,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        if let Some(workspace) = self.workspace_for_paths(&path_list, None, cx) {
            self.activate(workspace.clone(), source_workspace, window, cx);
            return Task::ready(Ok(workspace));
        }

        let paths = path_list.paths().to_vec();
        let app_state = self.workspace().read(cx).app_state().clone();
        let requesting_window = window.window_handle().downcast::<MultiWorkspace>();
        let fs = <dyn Fs>::global(cx);

        cx.spawn(async move |_this, cx| {
            let effective_path_list = if let Some(project_group) = project_group {
                let metadata_tasks: Vec<_> = paths
                    .iter()
                    .map(|path| fs.metadata(path.as_path()))
                    .collect();
                let metadata_results = futures::future::join_all(metadata_tasks).await;
                // Only fall back when every path is definitely absent; real
                // filesystem errors should not be treated as "missing".
                let all_paths_missing = !paths.is_empty()
                    && metadata_results
                        .into_iter()
                        // Ok(None) means the path is definitely absent
                        .all(|result| matches!(result, Ok(None)));

                if all_paths_missing {
                    project_group.path_list().clone()
                } else {
                    PathList::new(&paths)
                }
            } else {
                PathList::new(&paths)
            };

            if let Some(requesting_window) = requesting_window
                && let Some(workspace) = requesting_window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace
                            .workspace_for_paths(&effective_path_list, None, cx)
                            .inspect(|workspace| {
                                multi_workspace.activate(
                                    workspace.clone(),
                                    source_workspace.clone(),
                                    window,
                                    cx,
                                );
                            })
                    })
                    .ok()
                    .flatten()
            {
                return Ok(workspace);
            }

            let result = cx
                .update(|cx| {
                    Workspace::new_local(
                        effective_path_list.paths().to_vec(),
                        app_state,
                        requesting_window,
                        None,
                        init,
                        open_mode,
                        cx,
                    )
                })
                .await?;
            Ok(result.workspace)
        })
    }

    pub fn workspace(&self) -> &Entity<Workspace> {
        &self.held[self.displayed_index()].workspace
    }

    pub fn workspaces(&self) -> impl Iterator<Item = &Entity<Workspace>> {
        self.held.iter().map(|held| &held.workspace)
    }

    /// Adds a workspace to this window as persistent without changing which
    /// workspace is active. Unlike `activate()`, this always inserts into the
    /// persistent list regardless of sidebar state — it's used for system-
    /// initiated additions like deserialization and worktree discovery.
    pub fn add(&mut self, workspace: Entity<Workspace>, window: &Window, cx: &mut Context<Self>) {
        if self.is_workspace_retained(&workspace) {
            return;
        }
        let key = workspace.read(cx).project_group_key(cx);
        let index = self.hold(workspace, window, cx);
        self.pin(index, key, cx);
        telemetry::event!(
            "Workspace Added",
            workspace_count = self.held.iter().filter(|held| held.pinned).count()
        );
        cx.notify();
    }

    /// Ensures the workspace is in the multiworkspace and makes it the active one.
    pub fn activate(
        &mut self,
        workspace: Entity<Workspace>,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace() == &workspace {
            self.focus_active_workspace(window, cx);
            return;
        }

        let old_active_workspace = self.workspace().clone();
        let old_active_was_retained = self.active_workspace_is_retained();
        let should_retain_workspaces = self.multi_workspace_enabled(cx);

        if should_retain_workspaces && !old_active_was_retained {
            let key = old_active_workspace.read(cx).project_group_key(cx);
            let index = self.hold(old_active_workspace.clone(), window, cx);
            self.pin(index, key, cx);
        }

        let displayed = self.hold(workspace.clone(), window, cx);
        if should_retain_workspaces {
            let key = workspace.read(cx).project_group_key(cx);
            self.pin(displayed, key, cx);
        }

        // Publish the new active workspace before anyone reads the shared cell
        // to decide who owns the window chrome.
        self.active_workspace_id.set(workspace.entity_id());

        let stamp = self
            .held
            .iter()
            .filter_map(|held| held.activated_at)
            .max()
            .map_or(0, |max| max + 1);
        self.held[displayed].activated_at = Some(stamp);

        if !should_retain_workspaces && !old_active_was_retained {
            self.detach_workspace(&old_active_workspace, cx);
        }

        // The platform window is shared across all workspaces in this window.
        // The previously-active workspace left the title and edited indicator
        // reflecting its own state, so re-apply them from the newly-active
        // workspace (which is now the chrome owner per `owns_window_chrome`).
        workspace.update(cx, |workspace, cx| {
            workspace.refresh_window_state(window, cx);
        });

        cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged { source_workspace });
        self.handle_displayed_workspace_change(window, cx);
        self.serialize(cx);
        self.focus_active_workspace(window, cx);
        cx.notify();
    }

    /// Promotes the currently active workspace to persistent if it is
    /// transient, so it is retained across workspace switches even when
    /// the sidebar is closed. No-op if the workspace is already persistent.
    pub fn retain_active_workspace(&mut self, cx: &mut Context<Self>) {
        let index = self.displayed_index();
        if self.held[index].pinned {
            return;
        }
        let key = self.held[index].workspace.read(cx).project_group_key(cx);
        self.pin(index, key, cx);
        self.serialize(cx);
        cx.notify();
    }

    /// Detaches a workspace: clears session state, DB binding, cached
    /// group key, and emits `WorkspaceRemoved`. The DB row is preserved
    /// so the workspace still appears in the recent-projects list.
    fn detach_workspace(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        if let Some(index) = self.held_index(workspace) {
            assert_ne!(
                index,
                self.displayed_index(),
                "the displayed workspace must be re-pointed before it is detached"
            );
            self.held.remove(index);
        }
        cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(workspace.entity_id()));
        workspace.update(cx, |workspace, _cx| {
            workspace.session_id.take();
            workspace._schedule_serialize_workspace.take();
            workspace._serialize_workspace_task.take();
        });

        if let Some(workspace_id) = workspace.read(cx).database_id() {
            let db = crate::persistence::WorkspaceDb::global(cx);
            self.pending_removal_tasks.retain(|task| !task.is_ready());
            self.pending_removal_tasks
                .push(cx.background_spawn(async move {
                    db.set_session_binding(workspace_id, None, None)
                        .await
                        .log_err();
                }));
        }
    }

    fn sync_sidebar_to_workspace(&self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        if self.sidebar_open() {
            let sidebar_focus_handle = self.sidebar.as_ref().map(|s| s.focus_handle(cx));
            workspace.update(cx, |workspace, _| {
                workspace.set_sidebar_focus_handle(sidebar_focus_handle);
            });
        }
    }

    pub fn serialize(&mut self, cx: &mut Context<Self>) {
        // A project window is persisted by its owner.
        if self.project_window_owner.is_some() {
            return;
        }
        self._serialize_task = Some(cx.spawn(async move |this, cx| {
            let Ok(task) = this.update(cx, |this, cx| this.serialize_now(cx)) else {
                return;
            };
            task.await;
        }));
    }

    fn serialize_now(&mut self, cx: &mut Context<Self>) -> impl Future<Output = ()> + use<> {
        let state = MultiWorkspaceState {
            active_workspace_id: self.workspace().read(cx).database_id(),
            project_groups: self
                .project_groups
                .iter()
                .map(|group| {
                    crate::persistence::model::SerializedProjectGroup::from_group(
                        &group.key,
                        group.expanded,
                    )
                })
                .collect::<Vec<_>>(),
            sidebar_open: self.sidebar_open,
            sidebar_state: self.sidebar.as_ref().and_then(|s| s.serialized_state(cx)),
            project_windows: self.serialized_project_windows(cx),
        };
        let window_id = self.window_id;
        let kvp = db::kvp::KeyValueStore::global(cx);
        let is_project_window = self.project_window_owner.is_some();
        async move {
            if is_project_window {
                return;
            }
            crate::persistence::write_multi_workspace_state(&kvp, window_id, state).await;
        }
    }

    /// Used by the quit handler to ensure pending DB writes
    /// complete before the process exits.
    pub fn flush_serialization(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self._serialize_task.take();
        let serialization = self.serialize_now(cx);
        cx.spawn(async move |_, _| serialization.await)
    }

    pub fn flush_pending_serialization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        let mut tasks = Vec::new();
        for workspace in self.workspaces() {
            tasks.push(workspace.update(cx, |workspace, cx| {
                workspace.flush_serialization(window, cx)
            }));
        }
        tasks.append(&mut self.take_pending_removal_tasks());
        tasks.push(self.flush_serialization(cx));
        tasks
    }

    pub fn focus_active_workspace(&self, window: &mut Window, cx: &mut App) {
        let focus_handle = self.workspace().read(cx).fallback_focus_handle(window, cx);
        window.focus(&focus_handle, cx);
    }

    pub fn panel<T: Panel>(&self, cx: &App) -> Option<Entity<T>> {
        self.workspace().read(cx).panel::<T>(cx)
    }

    pub fn active_modal<V: ManagedView + 'static>(&self, cx: &App) -> Option<Entity<V>> {
        self.workspace().read(cx).active_modal::<V>(cx)
    }

    pub fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.add_panel(panel, window, cx);
        });
    }

    pub fn focus_panel<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<T>> {
        self.workspace()
            .update(cx, |workspace, cx| workspace.focus_panel::<T>(window, cx))
    }

    // used in a test
    pub fn toggle_modal<V: ModalView, B>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: B,
    ) where
        B: FnOnce(&mut Window, &mut gpui::Context<V>) -> V,
    {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, build);
        });
    }

    pub fn toggle_dock(
        &mut self,
        dock_side: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_dock(dock_side, window, cx);
        });
    }

    pub fn active_item_as<I: 'static>(&self, cx: &App) -> Option<Entity<I>> {
        self.workspace().read(cx).active_item_as::<I>(cx)
    }

    pub fn items_of_type<'a, T: Item>(
        &'a self,
        cx: &'a App,
    ) -> impl 'a + Iterator<Item = Entity<T>> {
        self.workspace().read(cx).items_of_type::<T>(cx)
    }

    pub fn database_id(&self, cx: &App) -> Option<WorkspaceId> {
        self.workspace().read(cx).database_id()
    }

    pub fn take_pending_removal_tasks(&mut self) -> Vec<Task<()>> {
        let tasks: Vec<Task<()>> = std::mem::take(&mut self.pending_removal_tasks)
            .into_iter()
            .filter(|task| !task.is_ready())
            .collect();
        tasks
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_expand_all_groups(&mut self) {
        self.set_all_groups_expanded(true);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn assert_project_group_key_integrity(&self, cx: &App) -> anyhow::Result<()> {
        let mut retained_ids: collections::HashSet<EntityId> = Default::default();
        for workspace in self
            .held
            .iter()
            .filter(|held| held.pinned)
            .map(|held| &held.workspace)
        {
            anyhow::ensure!(
                retained_ids.insert(workspace.entity_id()),
                "workspace {:?} is retained more than once",
                workspace.entity_id(),
            );

            let live_key = workspace.read(cx).project_group_key(cx);
            anyhow::ensure!(
                self.project_groups
                    .iter()
                    .any(|group| group.key == live_key),
                "workspace {:?} has live key {:?} but no project-group metadata",
                workspace.entity_id(),
                live_key,
            );
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_random_database_id(&mut self, cx: &mut Context<Self>) {
        self.workspace().update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        Self::new(workspace, window, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_workspace(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Workspace> {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        self.activate(workspace.clone(), None, window, cx);
        workspace
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_project_group(&mut self, group: ProjectGroup) {
        self.project_groups.push(ProjectGroupState {
            key: group.key,
            expanded: group.expanded,
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn create_test_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let app_state = self.workspace().read(cx).app_state().clone();
        let project = Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        );
        let new_workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        self.activate(new_workspace.clone(), None, window, cx);

        let weak_workspace = new_workspace.downgrade();
        let db = crate::persistence::WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let workspace_id = db.next_id().await.unwrap();
            let workspace = weak_workspace.upgrade().unwrap();
            let task: Task<()> = this
                .update_in(cx, |this, window, cx| {
                    let session_id = workspace.read(cx).session_id();
                    let window_id = window.window_handle().window_id().as_u64();
                    workspace.update(cx, |workspace, _cx| {
                        workspace.set_database_id(workspace_id);
                    });
                    this.serialize(cx);
                    let db = db.clone();
                    cx.background_spawn(async move {
                        db.set_session_binding(workspace_id, session_id, Some(window_id))
                            .await
                            .log_err();
                    })
                })
                .unwrap();
            task.await
        })
    }

    /// Assigns random database IDs to all retained workspaces, flushes
    /// workspace serialization (SQLite) and multi-workspace state (KVP),
    /// and writes session bindings so the serialized data can be read
    /// back by `last_session_workspace_locations` +
    /// `read_serialized_multi_workspaces`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn flush_all_serialization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        for workspace in self.workspaces() {
            workspace.update(cx, |ws, _cx| {
                if ws.database_id().is_none() {
                    ws.set_random_database_id();
                }
            });
        }

        let session_id = self.workspace().read(cx).session_id();
        let window_id_u64 = window.window_handle().window_id().as_u64();

        let mut tasks: Vec<Task<()>> = Vec::new();
        for workspace in self.workspaces() {
            tasks.push(workspace.update(cx, |ws, cx| ws.flush_serialization(window, cx)));
            if let Some(db_id) = workspace.read(cx).database_id() {
                let db = crate::persistence::WorkspaceDb::global(cx);
                let session_id = session_id.clone();
                tasks.push(cx.background_spawn(async move {
                    db.set_session_binding(db_id, session_id, Some(window_id_u64))
                        .await
                        .log_err();
                }));
            }
        }
        tasks.push(self.flush_serialization(cx));
        tasks
    }

    /// The best replacement candidate within one project group: its most
    /// recently displayed member, else its first pinned member, skipping
    /// `excluding` and disconnected projects.
    fn live_member_for_group(
        &self,
        key: &ProjectGroupKey,
        excluding: &[Entity<Workspace>],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let available = |workspace: &Entity<Workspace>| {
            !excluding.contains(workspace)
                && !workspace.read(cx).project().read(cx).is_disconnected(cx)
        };
        self.last_active_workspace_for_group(key, cx)
            .filter(&available)
            .or_else(|| {
                self.held
                    .iter()
                    .filter(|held| held.pinned)
                    .map(|held| held.workspace.clone())
                    .filter(|workspace| workspace.read(cx).project_group_key(cx) == *key)
                    .find(available)
            })
    }

    /// Removes one or more workspaces from this multi-workspace.
    ///
    /// Every workspace is first asked for consent (save prompts); no state
    /// changes until all consent. The rows are then deleted and, when the
    /// displayed workspace was among them, a replacement is chosen from what
    /// remains: another workspace in the same project, then a workspace in the
    /// nearest neighboring project, then an empty workspace. When the intent is
    /// `KeepProject` and the project has no other workspace, its root worktrees
    /// are reopened afterwards; the same applies to the adjacent local project
    /// when nothing at all remains.
    ///
    /// Returns `true` if any workspaces were actually removed.
    pub fn remove(
        &mut self,
        workspaces: impl IntoIterator<Item = Entity<Workspace>>,
        intent: RemovalIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        let workspaces: Vec<_> = workspaces.into_iter().collect();

        if workspaces.is_empty() {
            return Task::ready(Ok(false));
        }

        let original_active = self.workspace().clone();
        let group_key = original_active.read(cx).project_group_key(cx);

        // Record the neighborhood of the project as the user sees it now:
        // callers like `remove_project_group` delete the project row itself
        // before the removal task runs.
        let group_index = self
            .project_groups
            .iter()
            .position(|group| group.key == group_key);
        let neighbor_keys = self.neighbor_group_keys(group_index);
        let adjacent_key = group_index.and_then(|index| {
            self.project_groups
                .get(index + 1)
                .or_else(|| {
                    index
                        .checked_sub(1)
                        .and_then(|previous| self.project_groups.get(previous))
                })
                .map(|group| group.key.clone())
        });

        cx.spawn_in(window, async move |this, cx| {
            // Consent phase: run the standard close lifecycle for every
            // workspace being removed. Prompts only; no state changes.
            for workspace in &workspaces {
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
                    })?
                    .await?;

                if !should_continue {
                    return Ok(false);
                }
            }

            // Edit phase: one synchronous update. Delete the rows, then pick
            // the replacement from the rows that actually remain.
            let (removed_any, reopen_key) = this.update_in(cx, |this, window, cx| {
                let mut removed_any = false;
                let displayed_workspace = this.workspace().clone();

                for workspace in &workspaces {
                    if *workspace == displayed_workspace {
                        continue;
                    }
                    if this.held_index(workspace).is_some() {
                        this.detach_workspace(workspace, cx);
                        removed_any = true;
                    }
                }

                let mut reopen_key = None;
                if workspaces.contains(&displayed_workspace) {
                    let doomed = std::slice::from_ref(&displayed_workspace);

                    let same_group = this
                        .held
                        .iter()
                        .filter(|held| held.pinned && held.workspace != displayed_workspace)
                        .map(|held| held.workspace.clone())
                        .find(|workspace| workspace.read(cx).project_group_key(cx) == group_key);
                    if intent == RemovalIntent::KeepProject
                        && same_group.is_none()
                        && group_key.host().is_none()
                        && !group_key.path_list().is_empty()
                    {
                        reopen_key = Some(group_key.clone());
                    }

                    let replacement = same_group
                        .or_else(|| {
                            neighbor_keys
                                .iter()
                                .find_map(|key| this.live_member_for_group(key, doomed, cx))
                        })
                        .unwrap_or_else(|| {
                            if reopen_key.is_none() {
                                reopen_key = adjacent_key.clone().filter(|key| {
                                    key.host().is_none() && !key.path_list().is_empty()
                                });
                            }
                            let app_state = displayed_workspace.read(cx).app_state().clone();
                            let project = Project::local(
                                app_state.client.clone(),
                                app_state.node_runtime.clone(),
                                app_state.user_store.clone(),
                                app_state.languages.clone(),
                                app_state.fs.clone(),
                                None,
                                project::LocalProjectFlags::default(),
                                cx,
                            );
                            cx.new(|cx| Workspace::new(None, project, app_state, window, cx))
                        });

                    this.activate(replacement, None, window, cx);
                    this.detach_workspace(&displayed_workspace, cx);
                    removed_any = true;
                } else if *this.workspace() != original_active
                    && !workspaces.contains(&original_active)
                {
                    // Prompting switched the display away from where the user
                    // was; go back.
                    this.activate(original_active.clone(), None, window, cx);
                }

                if removed_any {
                    this.serialize(cx);
                    cx.notify();
                }

                (removed_any, reopen_key)
            })?;

            if let Some(key) = reopen_key {
                this.update_in(cx, |this, window, cx| {
                    this.find_or_create_local_workspace(
                        key.path_list().clone(),
                        Some(key),
                        None,
                        OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })?
                .await?;
            }

            Ok(removed_any)
        })
    }

    pub fn open_project(
        &mut self,
        paths: Vec<PathBuf>,
        open_mode: OpenMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        if self.multi_workspace_enabled(cx) {
            let empty_workspace = if self
                .workspace()
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .is_none()
            {
                Some(self.workspace().clone())
            } else {
                None
            };

            cx.spawn_in(window, async move |this, cx| {
                if let Some(empty_workspace) = empty_workspace.as_ref() {
                    let should_continue = empty_workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
                        })?
                        .await?;
                    if !should_continue {
                        return Ok(empty_workspace.clone());
                    }
                }

                let create_task = this.update_in(cx, |this, window, cx| {
                    this.find_or_create_local_workspace(
                        PathList::new(&paths),
                        None,
                        None,
                        OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })?;
                let new_workspace = create_task.await?;

                if let Some(empty_workspace) = empty_workspace
                    && empty_workspace != new_workspace
                {
                    this.update(cx, |this, cx| {
                        if this.is_workspace_retained(&empty_workspace) {
                            this.detach_workspace(&empty_workspace, cx);
                        }
                    })?;
                }

                Ok(new_workspace)
            })
        } else {
            let workspace = self.workspace().clone();
            cx.spawn_in(window, async move |_this, cx| {
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(crate::CloseIntent::ReplaceWindow, window, cx)
                    })?
                    .await?;
                if should_continue {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_workspace_for_paths(open_mode, paths, window, cx)
                        })?
                        .await
                } else {
                    Ok(workspace)
                }
            })
        }
    }
}

/// OTerminal: project windows — extra OS windows that belong to one project
/// group (tab) of their owning window.
///
/// A project window shows a second [`Workspace`] built on the group's
/// [`Project`], so both windows see the same folders and the same buffers
/// (edits appear in both), while each has its own panes, docks and
/// terminals. While another group is displayed in the owning window the
/// project window is hidden — not closed — so everything in it, including
/// running terminals, is intact when the group is displayed again.
impl MultiWorkspace {
    /// The window this window belongs to, when it is a project window.
    pub fn project_window_owner(&self) -> Option<&ProjectWindowOwner> {
        self.project_window_owner.as_ref()
    }

    pub fn is_project_window(&self) -> bool {
        self.project_window_owner.is_some()
    }

    fn set_project_window_owner(&mut self, owner: Option<ProjectWindowOwner>) {
        self.in_project_window.set(owner.is_some());
        self.project_window_owner = owner;
    }

    /// The open project windows of the group `key`, oldest first.
    pub fn project_windows_for_group(
        &self,
        key: &ProjectGroupKey,
        cx: &App,
    ) -> Vec<WindowHandle<MultiWorkspace>> {
        let open_windows = cx.windows();
        self.project_windows
            .iter()
            .filter(|project_window| {
                open_windows
                    .iter()
                    .any(|window| window.window_id() == project_window.window.window_id())
            })
            .filter(|project_window| {
                project_window
                    .project
                    .upgrade()
                    .is_some_and(|project| project.read(cx).project_group_key(cx) == *key)
            })
            .map(|project_window| project_window.window)
            .collect()
    }

    fn live_project_windows(&self, cx: &App) -> Vec<WindowHandle<MultiWorkspace>> {
        let open_windows = cx.windows();
        self.project_windows
            .iter()
            .map(|project_window| project_window.window)
            .filter(|handle| {
                open_windows
                    .iter()
                    .any(|window| window.window_id() == handle.window_id())
            })
            .collect()
    }

    /// Opens another window for the project displayed in this window. From a
    /// project window, the new window is added to the same owner.
    pub fn open_project_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<WindowHandle<MultiWorkspace>> {
        // Cascade from the window the request came from.
        let bounds = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => {
                let mut bounds = bounds;
                bounds.origin = bounds.origin + point(px(32.), px(32.));
                WindowBounds::Windowed(bounds)
            }
            maximized_or_fullscreen => maximized_or_fullscreen,
        };
        let display = window
            .display(cx)
            .and_then(|display| display.uuid().log_err());

        if let Some(owner) = &self.project_window_owner {
            return owner.window.update(cx, |owner, _window, cx| {
                owner.open_project_window_for_displayed_group(Some(bounds), display, cx)
            })?;
        }
        self.open_project_window_for_displayed_group(Some(bounds), display, cx)
    }

    fn open_project_window_for_displayed_group(
        &mut self,
        bounds: Option<WindowBounds>,
        display: Option<Uuid>,
        cx: &mut Context<Self>,
    ) -> Result<WindowHandle<MultiWorkspace>> {
        // Opening a window moves the focus to it, and on Windows activation
        // injects an Alt press: a shortcut that is still held (or repeating)
        // would then reach the new window and open another one. Requests that
        // close together are one request.
        let now = cx.background_executor().now();
        if let Some((opened_at, window)) = self.last_opened_project_window
            && now.saturating_duration_since(opened_at) < PROJECT_WINDOW_OPEN_DEBOUNCE
            && self
                .project_windows
                .iter()
                .any(|project_window| project_window.window == window)
        {
            return Ok(window);
        }

        let workspace = self.workspace().clone();
        let key = workspace.read(cx).project_group_key(cx);
        anyhow::ensure!(
            !key.path_list().paths().is_empty(),
            "open a folder before opening another window for it"
        );
        // The project must be a tab for its windows to follow it.
        self.retain_active_workspace(cx);
        let project = workspace.read(cx).project().clone();
        let handle = self.spawn_project_window(project, bounds, display, None, Vec::new(), cx)?;
        self.last_opened_project_window = Some((now, handle));
        self.serialize(cx);
        cx.notify();
        Ok(handle)
    }

    /// Opens a project window for `project`. With `database_id` it is a window
    /// of the last session, whose layout and items are restored from that
    /// workspace row; when the row can't be used, the window gets a new row
    /// and reopens `open_paths`.
    fn spawn_project_window(
        &mut self,
        project: Entity<Project>,
        bounds: Option<WindowBounds>,
        display: Option<Uuid>,
        database_id: Option<WorkspaceId>,
        open_paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Result<WindowHandle<MultiWorkspace>> {
        let app_state = self.workspace().read(cx).app_state().clone();
        let mut options = (app_state.build_window_options)(display, cx);
        if bounds.is_some() {
            options.window_bounds = bounds;
        }
        let owner_window = WindowHandle::<MultiWorkspace>::new(self.window_id);
        let placement = ProjectWindowPlacement::default();

        // Only local project windows are restored, and a row of a remote one
        // would be listed among the recent remote projects.
        let is_local = project.read(cx).is_local();
        let db = crate::persistence::WorkspaceDb::global(cx);
        let restored = database_id
            .filter(|_| is_local)
            .and_then(|id| Some((id, db.workspace_for_id(id)?)))
            // A row with paths or a window isn't a project window's: its id was
            // reused after the project window's row had been deleted.
            .filter(|(_, serialized_workspace)| {
                serialized_workspace.paths.is_empty() && serialized_workspace.window_id.is_none()
            });
        let database_id = restored.as_ref().map(|(id, _)| *id);
        let serialized_workspace = restored.map(|(_, serialized_workspace)| serialized_workspace);

        let handle = cx.open_window(options, {
            let project = project.clone();
            let placement = placement.clone();
            move |window, cx| {
                let workspace = cx.new(|cx| {
                    let mut workspace = Workspace::new(database_id, project, app_state, window, cx);
                    workspace.save_as_project_window();
                    workspace
                });
                let workspace_id = workspace.entity_id();
                cx.new(|cx| {
                    let mut multi_workspace = MultiWorkspace::new(workspace, window, cx);
                    multi_workspace.set_project_window_owner(Some(ProjectWindowOwner {
                        window: owner_window,
                        workspace_id,
                    }));
                    placement.set(Some(current_placement(window, cx)));
                    multi_workspace
                        ._subscriptions
                        .push(cx.observe_window_bounds(window, move |_, window, cx| {
                            placement.set(Some(current_placement(window, cx)));
                        }));
                    multi_workspace
                        ._subscriptions
                        .push(cx.on_release(move |_, cx| {
                            cx.defer(move |cx| {
                                owner_window
                                    .update(cx, |owner, _window, cx| {
                                        owner.schedule_project_window_sync(cx);
                                        owner.serialize(cx);
                                    })
                                    .ok();
                            });
                        }));
                    multi_workspace
                })
            }
        })?;

        let workspace = handle.update(cx, |multi_workspace, window, cx| {
            // Workspace windows are created invisible (`show: false`) and
            // revealed — with their saved placement applied — by activating
            // them, like `Workspace::new_local` does.
            window.activate_window();
            let workspace = multi_workspace.workspace().clone();
            workspace.update(cx, |workspace, cx| match serialized_workspace {
                Some(serialized_workspace) => {
                    Workspace::load_workspace(serialized_workspace, Vec::new(), window, cx)
                        .detach_and_log_err(cx);
                }
                None if !open_paths.is_empty() => {
                    workspace
                        .open_paths(
                            open_paths,
                            crate::OpenOptions {
                                visible: Some(crate::OpenVisible::None),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                        .detach();
                }
                None => {}
            });
            if database_id.is_none() && is_local {
                let workspace = workspace.downgrade();
                cx.spawn_in(window, async move |_, cx| {
                    let database_id = db.next_id().await?;
                    workspace.update_in(cx, |workspace, window, cx| {
                        workspace.set_database_id(database_id);
                        workspace.serialize_workspace_internal(window, cx).detach();
                    })?;
                    owner_window.update(cx, |owner, _window, cx| owner.serialize(cx))
                })
                .detach_and_log_err(cx);
            }
            workspace.downgrade()
        })?;

        self.project_windows.push(ProjectWindow {
            window: handle,
            project: project.downgrade(),
            workspace,
            placement,
        });
        log::info!(
            "opened project window {:?} for window {:?} ({} project windows)",
            handle.window_id(),
            self.window_id,
            self.project_windows.len()
        );
        self.schedule_project_window_sync(cx);
        Ok(handle)
    }

    /// Remembers project windows from the last session; each is reopened the
    /// next time its project group is displayed in this window.
    pub fn restore_project_windows(
        &mut self,
        project_windows: Vec<SerializedProjectWindow>,
        cx: &mut Context<Self>,
    ) {
        if self.project_window_owner.is_some() {
            return;
        }
        let persisted = project_windows.len();
        let valid = valid_restored_project_windows(project_windows);
        log::info!(
            "restoring {} of {persisted} persisted project windows for window {:?}",
            valid.len(),
            self.window_id
        );
        self.pending_project_windows.extend(valid);
        self.schedule_project_window_sync(cx);
    }

    fn handle_displayed_workspace_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(owner) = &self.project_window_owner
            && owner.workspace_id != self.workspace().entity_id()
        {
            // Another project was opened here: this is a regular window now.
            let owner_window = owner.window;
            self.set_project_window_owner(None);
            window.set_window_hidden(false);
            cx.defer(move |cx| {
                owner_window
                    .update(cx, |owner, _window, cx| {
                        owner.schedule_project_window_sync(cx);
                        owner.serialize(cx);
                    })
                    .ok();
            });
        }
        self.schedule_project_window_sync(cx);
    }

    /// Shows the project windows of the displayed group and hides the others,
    /// once the current update is done (so no window is borrowed).
    fn schedule_project_window_sync(&mut self, cx: &mut Context<Self>) {
        if self.project_windows.is_empty() && self.pending_project_windows.is_empty() {
            return;
        }
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| this.sync_project_windows(cx))
                .ok();
        });
    }

    fn sync_project_windows(&mut self, cx: &mut Context<Self>) {
        let owner_id = self.window_id;
        self.project_windows.retain(|project_window| {
            project_window.project.upgrade().is_some()
                && project_window.window.read(cx).is_ok_and(|multi_workspace| {
                    multi_workspace
                        .project_window_owner
                        .as_ref()
                        .is_some_and(|owner| owner.window.window_id() == owner_id)
                })
        });

        let displayed_key = self.workspace().read(cx).project_group_key(cx);
        if !displayed_key.path_list().paths().is_empty()
            && self.pending_project_windows.iter().any(|pending| {
                ProjectGroupKey::from(pending.project_group.clone()) == displayed_key
            })
        {
            let project = self.workspace().read(cx).project().clone();
            let (ready, pending): (Vec<_>, Vec<_>) =
                std::mem::take(&mut self.pending_project_windows)
                    .into_iter()
                    .partition(|pending| {
                        ProjectGroupKey::from(pending.project_group.clone()) == displayed_key
                    });
            self.pending_project_windows = pending;
            for restored in ready {
                self.spawn_project_window(
                    project.clone(),
                    restored
                        .bounds
                        .map(SerializedProjectWindowBounds::to_window_bounds),
                    restored.display,
                    restored.workspace_id,
                    restored.open_paths,
                    cx,
                )
                .log_err();
            }
            // Restored windows reappear behind this one: the user is looking
            // at this window, which keeps the focus.
            let owner_window = WindowHandle::<MultiWorkspace>::new(self.window_id);
            cx.defer(move |cx| {
                owner_window
                    .update(cx, |_, window, _cx| window.activate_window())
                    .log_err();
            });
        }

        for project_window in &self.project_windows {
            let hidden = project_window
                .project
                .upgrade()
                .is_none_or(|project| project.read(cx).project_group_key(cx) != displayed_key);
            let window_id = project_window.window.window_id();
            project_window
                .window
                .update(cx, |_, window, _cx| {
                    if window.is_window_hidden() != hidden {
                        log::debug!("project window {window_id:?} hidden: {hidden}");
                    }
                    window.set_window_hidden(hidden)
                })
                .log_err();
        }
    }

    /// The workspace rows of this window's project windows, open or still to
    /// be restored, which must outlive workspace garbage collection.
    pub fn project_window_database_ids(&self, cx: &App) -> Vec<WorkspaceId> {
        self.serialized_project_windows(cx)
            .into_iter()
            .filter_map(|project_window| project_window.workspace_id)
            .collect()
    }

    pub(crate) fn serialized_project_windows(&self, cx: &App) -> Vec<SerializedProjectWindow> {
        let mut serialized = Vec::new();
        for project_window in &self.project_windows {
            let Some(project) = project_window.project.upgrade() else {
                continue;
            };
            let key = project.read(cx).project_group_key(cx);
            // Remote projects need a connection before a window can be
            // restored for them.
            if key.path_list().paths().is_empty() || key.host().is_some() {
                continue;
            }
            let (bounds, display) = match project_window.placement.get() {
                Some((bounds, display)) => (
                    Some(SerializedProjectWindowBounds::from_window_bounds(bounds)),
                    display,
                ),
                None => (None, None),
            };
            let mut open_paths: Vec<PathBuf> = Vec::new();
            let mut workspace_id = None;
            if let Some(workspace) = project_window.workspace.upgrade() {
                workspace_id = workspace.read(cx).database_id();
                for item in workspace.read(cx).items(cx) {
                    if let Some(path) = item
                        .project_path(cx)
                        .and_then(|project_path| project.read(cx).absolute_path(&project_path, cx))
                        && !open_paths.contains(&path)
                    {
                        open_paths.push(path);
                    }
                }
            }
            serialized.push(SerializedProjectWindow {
                version: SerializedProjectWindow::CURRENT_VERSION,
                project_group: SerializedProjectGroup::from_group(&key, true),
                bounds,
                display,
                open_paths,
                workspace_id,
            });
        }
        serialized.extend(self.pending_project_windows.iter().cloned());
        serialized
    }
}

/// The most project windows restored for one project group; anything beyond
/// is stale state, not something a user keeps open.
pub(crate) const MAX_RESTORED_PROJECT_WINDOWS_PER_GROUP: usize = 8;

/// Drops persisted project windows that must not be reopened: entries from
/// before [`SerializedProjectWindow::CURRENT_VERSION`] (an early build left
/// project windows invisible, so users kept opening windows they never saw),
/// entries without paths or for remote projects, and any excess over
/// [`MAX_RESTORED_PROJECT_WINDOWS_PER_GROUP`] per project group.
pub(crate) fn valid_restored_project_windows(
    project_windows: Vec<SerializedProjectWindow>,
) -> Vec<SerializedProjectWindow> {
    let mut per_group: Vec<(ProjectGroupKey, usize)> = Vec::new();
    project_windows
        .into_iter()
        .filter(|window| window.version >= SerializedProjectWindow::CURRENT_VERSION)
        .filter(|window| {
            let key = ProjectGroupKey::from(window.project_group.clone());
            if key.path_list().paths().is_empty() || key.host().is_some() {
                return false;
            }
            match per_group.iter_mut().find(|(group, _)| *group == key) {
                Some((_, count)) => {
                    *count += 1;
                    *count <= MAX_RESTORED_PROJECT_WINDOWS_PER_GROUP
                }
                None => {
                    per_group.push((key, 1));
                    true
                }
            }
        })
        .collect()
}

fn current_placement(window: &Window, cx: &App) -> (WindowBounds, Option<Uuid>) {
    (
        window.window_bounds(),
        window
            .display(cx)
            .and_then(|display| display.uuid().log_err()),
    )
}

/// Closes project windows, running the usual save prompts. Returns `false`
/// when the user cancelled, in which case no window is closed.
async fn close_project_windows(
    windows: Vec<WindowHandle<MultiWorkspace>>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    log::info!(
        "closing {} project windows with their project tab",
        windows.len()
    );
    for (index, window) in windows.iter().enumerate() {
        if !crate::prepare_window_to_close(*window, CloseIntent::CloseWindow, cx).await? {
            for prepared in &windows[..index] {
                prepared
                    .update(cx, |multi_workspace, _window, cx| {
                        for workspace in multi_workspace.workspaces() {
                            workspace.update(cx, |workspace, _| workspace.removing = false);
                        }
                    })
                    .ok();
            }
            return Ok(false);
        }
    }
    for window in windows {
        window
            .update(cx, |_, window, _cx| window.remove_window())
            .log_err();
    }
    Ok(true)
}

impl Render for MultiWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let multi_workspace_enabled = self.multi_workspace_enabled(cx);
        let sidebar_side = self.sidebar_side(cx);
        let sidebar_on_right = sidebar_side == SidebarSide::Right;

        let sidebar: Option<AnyElement> = if multi_workspace_enabled && self.sidebar_open() {
            self.sidebar.as_ref().map(|sidebar_handle| {
                let weak = cx.weak_entity();

                let sidebar_width = sidebar_handle.width(cx);
                let resize_handle = deferred(
                    div()
                        .id("sidebar-resize-handle")
                        .absolute()
                        .when(!sidebar_on_right, |el| {
                            el.right(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                        })
                        .when(sidebar_on_right, |el| {
                            el.left(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                        })
                        .top(px(0.))
                        .h_full()
                        .w(SIDEBAR_RESIZE_HANDLE_SIZE)
                        .cursor_col_resize()
                        .on_drag(DraggedSidebar, |dragged, _, _, cx| {
                            cx.stop_propagation();
                            cx.new(|_| dragged.clone())
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                            if event.click_count == 2 {
                                weak.update(cx, |this, cx| {
                                    if let Some(sidebar) = this.sidebar.as_mut() {
                                        sidebar.set_width(None, cx);
                                    }
                                    this.serialize(cx);
                                })
                                .ok();
                                cx.stop_propagation();
                            } else {
                                weak.update(cx, |this, cx| {
                                    this.serialize(cx);
                                })
                                .ok();
                            }
                        })
                        .occlude(),
                );

                div()
                    .id("sidebar-container")
                    .relative()
                    .h_full()
                    .w(sidebar_width)
                    .flex_shrink_0()
                    .child(sidebar_handle.to_any())
                    .child(resize_handle)
                    .into_any_element()
            })
        } else {
            None
        };

        let (left_sidebar, right_sidebar) = if sidebar_on_right {
            (None, sidebar)
        } else {
            (sidebar, None)
        };

        let ui_font = theme_settings::setup_ui_font(window, cx);
        let text_color = cx.theme().colors().text;
        let background_image = cx
            .theme()
            .styles
            .background_image
            .as_ref()
            .map(|file_name| {
                div().absolute().inset_0().overflow_hidden().child(
                    img(paths::themes_dir().join(file_name.as_ref()))
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
            });

        let workspace = self.workspace().clone();
        let workspace_key_context = workspace.update(cx, |workspace, cx| workspace.key_context(cx));
        let root = workspace.update(cx, |workspace, cx| workspace.actions(h_flex(), window, cx));

        client_side_decorations(
            root.key_context(workspace_key_context)
                .relative()
                .size_full()
                .font(ui_font)
                .text_color(text_color)
                .on_action(cx.listener(Self::close_window))
                // Project navigation drives OTerminal's project tabs and works
                // whether or not a sidebar is registered.
                .on_action(cx.listener(|this: &mut Self, _: &NextProject, window, cx| {
                    this.cycle_project_group(true, window, cx);
                }))
                .on_action(
                    cx.listener(|this: &mut Self, _: &PreviousProject, window, cx| {
                        this.cycle_project_group(false, window, cx);
                    }),
                )
                .on_action(
                    cx.listener(|this: &mut Self, _: &MoveProjectUp, _window, cx| {
                        let key = this.project_group_key_for_workspace(this.workspace(), cx);
                        this.move_project_group_up(&key, cx);
                    }),
                )
                .on_action(
                    cx.listener(|this: &mut Self, _: &MoveProjectDown, _window, cx| {
                        let key = this.project_group_key_for_workspace(this.workspace(), cx);
                        this.move_project_group_down(&key, cx);
                    }),
                )
                .when(self.project_group_keys().len() >= 2, |el| {
                    el.on_action(cx.listener(
                        |this: &mut Self, _: &MoveProjectToNewWindow, window, cx| {
                            let key = this.project_group_key_for_workspace(this.workspace(), cx);
                            this.open_project_group_in_new_window(&key, window, cx)
                                .detach_and_log_err(cx);
                        },
                    ))
                })
                .when(
                    self.multi_workspace_enabled(cx) && self.sidebar.is_some(),
                    |this| {
                        this.on_action(cx.listener(
                            |this: &mut Self, _: &ToggleWorkspaceSidebar, window, cx| {
                                this.toggle_sidebar(window, cx);
                            },
                        ))
                        .on_action(cx.listener(
                            |this: &mut Self, _: &CloseWorkspaceSidebar, window, cx| {
                                this.close_sidebar_action(window, cx);
                            },
                        ))
                        .on_action(cx.listener(
                            |this: &mut Self, _: &FocusWorkspaceSidebar, window, cx| {
                                this.focus_sidebar(window, cx);
                            },
                        ))
                        .on_action(cx.listener(
                            |this: &mut Self, action: &ToggleThreadSwitcher, window, cx| {
                                if let Some(sidebar) = &this.sidebar {
                                    sidebar.toggle_thread_switcher(action.select_last, window, cx);
                                }
                            },
                        ))
                        .on_action(cx.listener(|this: &mut Self, _: &NextThread, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.cycle_thread(true, window, cx);
                            }
                        }))
                        .on_action(cx.listener(
                            |this: &mut Self, _: &PreviousThread, window, cx| {
                                if let Some(sidebar) = &this.sidebar {
                                    sidebar.cycle_thread(false, window, cx);
                                }
                            },
                        ))
                    },
                )
                .when(
                    self.sidebar_open() && self.multi_workspace_enabled(cx),
                    |this| {
                        this.on_drag_move(cx.listener(
                            move |this: &mut Self,
                                  e: &DragMoveEvent<DraggedSidebar>,
                                  window,
                                  cx| {
                                if let Some(sidebar) = &this.sidebar {
                                    let new_width = if sidebar_on_right {
                                        window.bounds().size.width - e.event.position.x
                                    } else {
                                        e.event.position.x
                                    };
                                    sidebar.set_width(Some(new_width), cx);
                                }
                            },
                        ))
                    },
                )
                .children(background_image)
                .children(left_sidebar)
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .size_full()
                        .overflow_hidden()
                        .child(self.workspace().clone()),
                )
                .children(right_sidebar)
                .child(self.workspace().read(cx).modal_layer.clone())
                .children(self.sidebar_overlay.as_ref().map(|view| {
                    deferred(div().absolute().size_full().inset_0().occlude().child(
                        v_flex().h(px(0.0)).top_20().items_center().child(
                            h_flex().occlude().child(view.clone()).on_mouse_down(
                                MouseButton::Left,
                                |_, _, cx| {
                                    cx.stop_propagation();
                                },
                            ),
                        ),
                    ))
                    .with_priority(2)
                })),
            window,
            cx,
        )
    }
}
