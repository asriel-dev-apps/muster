use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use muster_core::{AgentInfo, AgentKind, AgentState, FocusDir, PaneId, Rect, SplitDir, TabId};
use muster_term::{CursorState, GridSnapshot};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("base64 decode error: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, ProtoError>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Attach {
        cols: u16,
        rows: u16,
    },
    Input {
        pane: PaneId,
        bytes_b64: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Action {
        action: ClientAction,
    },
    /// Semantic agent status report (e.g. from `muster report` or a hook
    /// integration). Highest-priority signal: takes precedence over output
    /// heuristics for a suppression window (see muster-server).
    AgentReport {
        pane: PaneId,
        state: AgentState,
        agent: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientAction {
    SplitH,
    SplitV,
    ClosePane,
    FocusDir { dir: FocusDir },
    ResizeSplit { dir: FocusDir, delta_percent: u16 },
    ZoomToggle,
    NewTab,
    NextTab,
    PrevTab,
    Detach,
    KillServer,
    JumpNextDone,
    JumpNextBlocked,
    JumpBack,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    AttachOk {
        session: String,
        layout: LayoutView,
        snapshots: Vec<PaneSnapshot>,
    },
    Output {
        pane: PaneId,
        bytes_b64: String,
    },
    LayoutChanged {
        layout: LayoutView,
        new_snapshots: Vec<PaneSnapshot>,
    },
    PaneExited {
        pane: PaneId,
    },
    ClientDetached {
        reason: String,
    },
    ServerShutdown,
    /// A pane's agent state (and/or kind) changed. Used by the client to
    /// refresh the sidebar/badge without waiting for a full LayoutChanged.
    AgentStateChanged {
        pane: PaneId,
        state: AgentState,
        kind: AgentKind,
    },
    Notify {
        pane: PaneId,
        state: AgentState,
        agent: String,
        title: String,
        body: String,
        backend: NotifyBackend,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyBackend {
    Osc,
    Bell,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LayoutView {
    pub session: String,
    pub tabs: Vec<TabView>,
    pub active: usize,
    pub panes: Vec<PaneRect>,
    pub focused: PaneId,
    pub zoomed: Option<PaneId>,
    /// Unread `done_queue` / `blocked_queue` lengths, for the status bar badge.
    pub unread_done: usize,
    pub unread_blocked: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TabView {
    pub id: TabId,
    pub title: String,
    pub active: bool,
    /// All panes in this tab (not just the active tab), for the sidebar tree.
    pub panes: Vec<PaneAgentView>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PaneRect {
    pub pane: PaneId,
    pub rect: Rect,
    pub focused: bool,
    pub agent: AgentInfo,
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PaneAgentView {
    pub pane: PaneId,
    pub agent: AgentInfo,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PaneSnapshot {
    pub pane: PaneId,
    pub snapshot: GridSnapshot,
    pub app_cursor_keys: bool,
    pub cursor: CursorState,
}

pub fn encode_bytes(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn decode_bytes(bytes_b64: &str) -> Result<Vec<u8>> {
    Ok(STANDARD.decode(bytes_b64)?)
}

pub fn to_line<T: Serialize>(value: &T) -> Result<String> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

pub fn request_from_line(line: &str) -> Result<Request> {
    Ok(serde_json::from_str(line.trim_end())?)
}

pub fn server_msg_from_line(line: &str) -> Result<ServerMsg> {
    Ok(serde_json::from_str(line.trim_end())?)
}

pub fn split_dir_from_action(action: &ClientAction) -> Option<SplitDir> {
    match action {
        ClientAction::SplitH => Some(SplitDir::Horizontal),
        ClientAction::SplitV => Some(SplitDir::Vertical),
        _ => None,
    }
}

pub fn socket_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MUSTER_SOCK_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            return home
                .join("Library")
                .join("Application Support")
                .join("muster");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            return PathBuf::from(runtime).join("muster");
        }
        let uid = unsafe { libc::geteuid() };
        return PathBuf::from("/tmp").join(format!("muster-{uid}"));
    }
    PathBuf::from("/tmp").join("muster")
}

pub fn socket_path(session: &str) -> PathBuf {
    socket_dir().join(format!("{session}.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use muster_term::{Cell, CellFlags, Color, CursorShape, CursorState};

    fn snapshot() -> GridSnapshot {
        GridSnapshot {
            cols: 1,
            rows: 1,
            cells: vec![Cell {
                text: "x".to_string(),
                fg: Color::Default,
                bg: Color::Indexed(1),
                flags: CellFlags {
                    bold: true,
                    ..CellFlags::default()
                },
                wide: false,
                wide_spacer: false,
            }],
            cursor: CursorState {
                row: 0,
                col: 0,
                visible: true,
                shape: CursorShape::Block,
            },
        }
    }

    #[test]
    fn request_round_trip() {
        let requests = [
            Request::Attach { cols: 80, rows: 24 },
            Request::Input {
                pane: PaneId::new(1),
                bytes_b64: encode_bytes(b"hello"),
            },
            Request::Resize {
                cols: 100,
                rows: 40,
            },
            Request::Action {
                action: ClientAction::FocusDir {
                    dir: FocusDir::Right,
                },
            },
            Request::Action {
                action: ClientAction::ResizeSplit {
                    dir: FocusDir::Left,
                    delta_percent: 5,
                },
            },
            Request::Action {
                action: ClientAction::ZoomToggle,
            },
            Request::Action {
                action: ClientAction::JumpNextDone,
            },
            Request::Action {
                action: ClientAction::JumpNextBlocked,
            },
            Request::Action {
                action: ClientAction::JumpBack,
            },
            Request::AgentReport {
                pane: PaneId::new(1),
                state: AgentState::Blocked,
                agent: Some("claude".to_string()),
            },
            Request::AgentReport {
                pane: PaneId::new(2),
                state: AgentState::Done,
                agent: None,
            },
        ];
        for request in requests {
            let line = to_line(&request).expect("serialize");
            assert_eq!(request_from_line(&line).expect("deserialize"), request);
        }
    }

    #[test]
    fn server_msg_round_trip() {
        let agent = AgentInfo {
            kind: AgentKind::Claude,
            state: AgentState::Working,
            since_ms: 4_200,
        };
        let layout = LayoutView {
            session: "main".to_string(),
            tabs: vec![TabView {
                id: TabId::new(1),
                title: "1".to_string(),
                active: true,
                panes: vec![PaneAgentView {
                    pane: PaneId::new(1),
                    agent: agent.clone(),
                }],
            }],
            active: 0,
            panes: vec![PaneRect {
                pane: PaneId::new(1),
                rect: Rect::new(0, 0, 80, 23),
                focused: true,
                agent,
                cwd: Some("/tmp/muster".to_string()),
            }],
            focused: PaneId::new(1),
            zoomed: None,
            unread_done: 1,
            unread_blocked: 0,
        };
        let messages = [
            ServerMsg::AttachOk {
                session: "main".to_string(),
                layout: layout.clone(),
                snapshots: vec![PaneSnapshot {
                    pane: PaneId::new(1),
                    snapshot: snapshot(),
                    app_cursor_keys: true,
                    cursor: CursorState {
                        row: 0,
                        col: 0,
                        visible: true,
                        shape: CursorShape::Block,
                    },
                }],
            },
            ServerMsg::Output {
                pane: PaneId::new(1),
                bytes_b64: encode_bytes(b"hi"),
            },
            ServerMsg::LayoutChanged {
                layout,
                new_snapshots: Vec::new(),
            },
            ServerMsg::PaneExited {
                pane: PaneId::new(1),
            },
            ServerMsg::ClientDetached {
                reason: "another client attached".to_string(),
            },
            ServerMsg::ServerShutdown,
            ServerMsg::AgentStateChanged {
                pane: PaneId::new(1),
                state: AgentState::Done,
                kind: AgentKind::Codex,
            },
            ServerMsg::AgentStateChanged {
                pane: PaneId::new(2),
                state: AgentState::Blocked,
                kind: AgentKind::Custom("my-agent".to_string()),
            },
            ServerMsg::Notify {
                pane: PaneId::new(1),
                state: AgentState::Done,
                agent: "claude".to_string(),
                title: "pane 1".to_string(),
                body: "claude @ pane 1 — done (4m12s)".to_string(),
                backend: NotifyBackend::Osc,
            },
        ];
        for message in messages {
            let line = to_line(&message).expect("serialize");
            assert_eq!(server_msg_from_line(&line).expect("deserialize"), message);
        }
    }

    #[test]
    fn bytes_round_trip() {
        let bytes = b"\0hello\nworld";
        assert_eq!(decode_bytes(&encode_bytes(bytes)).expect("decode"), bytes);
    }
}
