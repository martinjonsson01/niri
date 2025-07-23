use std::collections::HashMap;
use std::iter::repeat_with;
use std::sync::Arc;

use niri_config::{FloatOrInt, FloatingPosition, PresetSize, RelativeTo};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Coordinate, Logical, Rectangle};
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use wayland_backend::server::ClientId;
use xx_session_manager_v1::XxSessionManagerV1;
use xx_session_v1::XxSessionV1;
use xx_toplevel_session_v1::XxToplevelSessionV1;

use super::raw::xx_session_management::v1::server::{
    xx_session_manager_v1, xx_session_v1, xx_toplevel_session_v1,
};
use crate::layout::workspace::WorkspaceId;
use crate::protocols::EmptyData;
use crate::window::Unmapped;

const VERSION: u32 = 1;

/// Used to globally identify a session.
pub type SessionId = String;

/// Session data for all applications.
///
/// A global object shared by all clients.
pub struct SessionManagerState {
    /// Maps session IDs to `xx_session_v1` data.
    sessions: HashMap<SessionId, SessionState>,
}

pub struct SessionManagerGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
}

impl SessionManagerState {
    pub fn new<D, F>(display: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<XxSessionManagerV1, SessionManagerGlobalData>,
        D: Dispatch<XxSessionManagerV1, EmptyData>,
        D: Dispatch<XxSessionV1, SessionState>,
        D: Dispatch<XxToplevelSessionV1, ToplevelSessionState>,
        D: SessionManagementHandler,
        D: 'static,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let global_data = SessionManagerGlobalData {
            filter: Box::new(filter),
        };
        display.create_global::<D, XxSessionManagerV1, _>(VERSION, global_data);

        Self {
            sessions: HashMap::new(),
        }
    }
}

impl<D> GlobalDispatch2<XxSessionManagerV1, D> for SessionManagerGlobalData
where
    D: Dispatch<XxSessionManagerV1, EmptyData>,
    D: Dispatch<XxSessionV1, SessionState>,
    D: Dispatch<XxToplevelSessionV1, ToplevelSessionState>,
    D: SessionManagementHandler,
    D: 'static,
{
    fn bind(
        &self,
        _state: &mut D,
        _display: &DisplayHandle,
        _client: &Client,
        manager: New<XxSessionManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(manager, EmptyData);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<XxSessionManagerV1, D> for EmptyData
where
    D: Dispatch<XxSessionV1, SessionState>,
    D: Dispatch<XxToplevelSessionV1, ToplevelSessionState>,
    D: SessionManagementHandler,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        client: &Client,
        manager: &XxSessionManagerV1,
        request: xx_session_manager_v1::Request,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            xx_session_manager_v1::Request::Destroy => return,
            xx_session_manager_v1::Request::GetSession {
                id,
                session: maybe_session_id,
                ..
            } => {
                let session_id = maybe_session_id.unwrap_or_else(|| {
                    // session_id was not provided, so generate one.
                    repeat_with(fastrand::alphanumeric).take(32).collect()
                });

                let sessions = &mut state.session_management_state().sessions;

                let restoring = sessions.contains_key(&session_id);

                let client_id = client.id();
                let new_session_state = SessionState::new(session_id.clone());
                let session_state = sessions
                    .entry(session_id.clone())
                    .or_insert(new_session_state);

                if session_state.owned_by_client == Some(client_id.clone()) {
                    manager.post_error(
                        xx_session_manager_v1::Error::InUse,
                        "session already in use",
                    );
                    return;
                }
                session_state.owned_by_client = Some(client_id);

                let session = data_init.init(id, session_state.clone());

                if restoring {
                    session.restored();
                    debug!("restored session `{}`", session_id);
                } else {
                    session.created(session_id.clone());
                    debug!("created session `{}`", session_id);
                }
            }
        }
    }
}

/// Handler trait for session-management.
pub trait SessionManagementHandler {
    /// Get a mutable reference to the session management state.
    fn session_management_state(&mut self) -> &mut SessionManagerState;
    /// Get a reference to the [`XdgShellState`].
    fn xdg_shell_state(&self) -> &XdgShellState;
    fn unmapped_windows(&mut self) -> &mut HashMap<WlSurface, Unmapped>;
}

/// Used to identify what window is being restored,
/// and may be used by clients to store window specific state within the session.
pub type ToplevelId = String;

/// The session data for an application's windows.
///
/// Corresponds to `xx_session_v1`.
#[derive(Debug, Clone)]
pub struct SessionState {
    session_id: SessionId,
    owned_by_client: Option<ClientId>,
    /// Maps toplevel IDs ("names") to `xx_toplevel_session_v1` data.
    sessions: Arc<HashMap<ToplevelId, ToplevelSessionState>>,
}

impl SessionState {
    fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            owned_by_client: None,
            sessions: Default::default(),
        }
    }
}

/// The session data for a single toplevel window.
///
/// Corresponds to `xx_toplevel_session_v1`.
#[derive(Debug, Clone)]
pub struct ToplevelSessionState {
    toplevel_id: ToplevelId,
    workspace: Option<ToplevelSessionWorkspace>,
    window: Option<ToplevelSessionWindow>,
}

impl ToplevelSessionState {
    fn new(toplevel_id: ToplevelId) -> Self {
        Self {
            toplevel_id,
            workspace: None,
            window: None,
        }
    }

    pub fn initial_workspace(&self) -> Option<&ToplevelSessionWorkspace> {
        self.workspace.as_ref()
    }

    pub fn initial_column_index(&self) -> Option<usize> {
        self.window.as_ref().and_then(|window| match window {
            ToplevelSessionWindow::Scrolling { column_index, .. } => Some(*column_index),
            _ => None,
        })
    }

    pub fn was_full_width(&self) -> Option<bool> {
        self.window.as_ref().and_then(|window| match window {
            ToplevelSessionWindow::Scrolling { is_full_width, .. } => Some(*is_full_width),
            _ => None,
        })
    }

    pub fn was_floating(&self) -> Option<bool> {
        self.window
            .as_ref()
            .map(|window| matches!(window, ToplevelSessionWindow::Floating { .. }))
    }

    pub fn initial_width(&self) -> Option<PresetSize> {
        self.window.as_ref().and_then(|window| match window {
            ToplevelSessionWindow::Scrolling { width, .. } => Some(width.clone()),
            ToplevelSessionWindow::Floating { geometry, .. } => {
                Some(PresetSize::Fixed(geometry.size.w))
            }
        })
    }

    pub fn initial_height(&self) -> Option<PresetSize> {
        self.window.as_ref().and_then(|window| match window {
            ToplevelSessionWindow::Scrolling { height, .. } => Some(height.clone()),
            ToplevelSessionWindow::Floating { geometry, .. } => {
                Some(PresetSize::Fixed(geometry.size.h))
            }
        })
    }

    pub fn initial_floating_position(&self) -> Option<FloatingPosition> {
        self.window.as_ref().and_then(|window| match window {
            ToplevelSessionWindow::Floating { geometry } => Some(FloatingPosition {
                x: FloatOrInt(geometry.loc.x.to_f64()),
                y: FloatOrInt(geometry.loc.y.to_f64()),
                relative_to: RelativeTo::TopLeft,
            }),
            _ => None,
        })
    }
}

/// Identifies a workspace by name (if it has one) or an ID.
#[derive(Debug, Clone)]
pub enum ToplevelSessionWorkspace {
    Named(String),
    Unnamed(WorkspaceId),
}

/// Describes where a toplevel window is located.
#[derive(Debug, Clone)]
pub enum ToplevelSessionWindow {
    /// The window is in a scrollable-tiling space.
    Scrolling {
        /// Where in the scrollable-tiling space the window is located.
        column_index: usize,

        /// How wide the window should be.
        width: PresetSize,

        /// How tall the window should be.
        height: PresetSize,

        /// Whether the column is full-width.
        is_full_width: bool,
    },

    /// The window is in a floating space.
    Floating {
        /// Where the window is located and its size.
        geometry: Rectangle<i32, Logical>,
    },
}

impl<D> Dispatch2<XxSessionV1, D> for SessionState
where
    D: Dispatch<XxToplevelSessionV1, ToplevelSessionState>,
    D: SessionManagementHandler,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        session: &XxSessionV1,
        request: xx_session_v1::Request,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            xx_session_v1::Request::Destroy => {
                let sessions = &mut state.session_management_state().sessions;
                sessions.remove(&self.session_id);
                debug!("destroyed session `{}`", self.session_id);
            }
            xx_session_v1::Request::Remove => {
                unimplemented!("xx_session_v1::remove")
            }
            xx_session_v1::Request::AddToplevel {
                id,
                toplevel,
                name: toplevel_id,
            } => {
                let Some(surface) = state.xdg_shell_state().get_toplevel(&toplevel) else {
                    error!("Tried to add a toplevel session with an invalid toplevel");
                    return;
                };

                if self.sessions.contains_key(&toplevel_id) {
                    session.post_error(
                        xx_session_v1::Error::NameInUse,
                        "toplevel name is already present in session",
                    );
                    return;
                }

                if !state.unmapped_windows().contains_key(surface.wl_surface()) {
                    session.post_error(
                        xx_session_v1::Error::AlreadyMapped,
                        "toplevel was already mapped when restored",
                    );
                    return;
                }

                let toplevel_session_state = ToplevelSessionState::new(toplevel_id.clone());
                data_init.init(id, toplevel_session_state.clone());

                let mut sessions = Arc::clone(&self.sessions);
                let Some(sessions) = Arc::get_mut(&mut sessions) else {
                    error!("Failed to acquire mutable reference to toplevel sessions");
                    return;
                };

                sessions.insert(toplevel_id, toplevel_session_state.clone());
            }
            xx_session_v1::Request::RestoreToplevel {
                id,
                toplevel,
                name: toplevel_id,
            } => {
                let Some(surface) = state.xdg_shell_state().get_toplevel(&toplevel) else {
                    error!("Tried to restore a toplevel session with an invalid toplevel");
                    return;
                };

                if self.sessions.contains_key(&toplevel_id) {
                    session.post_error(
                        xx_session_v1::Error::NameInUse,
                        "toplevel name is already present in session",
                    );
                    return;
                }

                let Some(unmapped) = state.unmapped_windows().get_mut(surface.wl_surface()) else {
                    session.post_error(
                        xx_session_v1::Error::AlreadyMapped,
                        "toplevel was already mapped when restored",
                    );
                    return;
                };

                let toplevel_session_state = ToplevelSessionState::new(toplevel_id.clone());

                data_init.init(id, toplevel_session_state.clone());

                let mut sessions = Arc::clone(&self.sessions);
                let Some(sessions) = Arc::get_mut(&mut sessions) else {
                    error!("Failed to acquire mutable reference to toplevel sessions");
                    return;
                };

                sessions.insert(toplevel_id, toplevel_session_state.clone());

                unmapped.session = Some(toplevel_session_state);
            }
        }
    }
}

impl<D> Dispatch2<XxToplevelSessionV1, D> for ToplevelSessionState
where
    D: SessionManagementHandler,
    D: 'static,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        toplevel_session: &XxToplevelSessionV1,
        request: xx_toplevel_session_v1::Request,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            xx_toplevel_session_v1::Request::Destroy => {
                unimplemented!("xx_toplevel_session_v1::destroy")
            }
            xx_toplevel_session_v1::Request::Remove => {
                unimplemented!("xx_toplevel_session_v1::remove")
            }
        }
    }
}
