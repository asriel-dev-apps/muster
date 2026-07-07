mod agent;

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent::{AgentProfiles, AgentQueues, AgentRuntime};
use muster_core::{
    AgentInfo, AgentKind, AgentState, FocusDir, LayoutTree, PaneId, Rect, Session, SplitDir, Tab,
    TabId,
};
use muster_keys::{NotificationBackend, NotificationConfig};
use muster_proto::{
    ClientAction, LayoutView, NotifyBackend, PaneAgentView, PaneRect, PaneSnapshot, Request,
    ServerMsg, TabView, decode_bytes, encode_bytes, request_from_line, socket_path,
    split_dir_from_action, to_line,
};
use muster_term::TermEmulator;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

const SCROLLBACK_LINES: usize = 10_000;
/// Interval between agent-detection ticks: quiet-timeout checks run
/// immediately, and a `ps` process scan is kicked off asynchronously.
const AGENT_TICK_INTERVAL: Duration = Duration::from_secs(2);
/// Maximum depth of the jump-back history stack.
const JUMP_STACK_DEPTH: usize = 16;
const DUPLICATE_SUPPRESS_WINDOW: Duration = Duration::from_secs(3);
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

type ClientTx = mpsc::UnboundedSender<ServerMsg>;
type ActiveClient = Arc<Mutex<Option<(u64, ClientTx)>>>;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Proto(#[from] muster_proto::ProtoError),
    #[error("pty error: {0}")]
    Pty(String),
    #[error("server channel closed")]
    ChannelClosed,
    #[error("pane {0} not found")]
    PaneNotFound(PaneId),
}

pub type Result<T> = std::result::Result<T, ServerError>;

#[derive(Clone, Debug)]
enum Event {
    AttachSnapshot {
        conn_id: u64,
        layout: LayoutView,
        snapshots: Vec<PaneSnapshot>,
    },
    ResyncSnapshot {
        conn_id: u64,
        layout: LayoutView,
        snapshots: Vec<PaneSnapshot>,
    },
    PaneOutput {
        pane: PaneId,
        bytes: Vec<u8>,
    },
    LayoutChanged,
    PaneExited {
        pane: PaneId,
    },
    ServerShutdown,
    AgentStateChanged {
        pane: PaneId,
        state: AgentState,
        kind: AgentKind,
    },
    Notify(NotificationMessage),
}

#[derive(Clone, Debug)]
struct AgentTransition {
    pane: PaneId,
    before: AgentState,
    after: AgentState,
    kind: AgentKind,
    title: String,
    working_elapsed: Duration,
    focused: bool,
}

#[derive(Clone, Debug)]
struct NotificationMessage {
    pane: PaneId,
    state: AgentState,
    agent: String,
    title: String,
    body: String,
    backend: NotifyBackend,
}

pub trait NativeNotifier: Send + Sync {
    fn notify(&self, title: &str, body: &str) -> Result<()>;
}

struct SystemNativeNotifier;

impl NativeNotifier for SystemNativeNotifier {
    fn notify(&self, title: &str, body: &str) -> Result<()> {
        send_native_notification(title, body)
    }
}

#[derive(Debug)]
enum Command {
    Attach {
        conn_id: u64,
        cols: u16,
        rows: u16,
    },
    Resync {
        conn_id: u64,
    },
    Input {
        pane: PaneId,
        bytes: Vec<u8>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Action(ClientAction),
    PaneOutput {
        pane: PaneId,
        bytes: Vec<u8>,
    },
    PaneExited {
        pane: PaneId,
    },
    AgentReport {
        pane: PaneId,
        state: AgentState,
        agent_name: Option<String>,
    },
    AgentTick,
    ProcessScan {
        ps_output: String,
        cwd_by_pane: HashMap<PaneId, Option<String>>,
    },
}

struct Notifier {
    config: NotificationConfig,
    native: Arc<dyn NativeNotifier>,
    last: HashMap<PaneId, (AgentState, Instant)>,
}

impl Notifier {
    fn new(config: NotificationConfig, native: Arc<dyn NativeNotifier>) -> Self {
        Self {
            config,
            native,
            last: HashMap::new(),
        }
    }

    fn notify_transition(
        &mut self,
        transition: &AgentTransition,
        attached: bool,
    ) -> Option<NotificationMessage> {
        let now = Instant::now();
        if !self.should_notify(transition, now, attached) {
            return None;
        }
        let agent = transition.kind.to_string();
        let body = format_notification_body(
            &agent,
            &transition.title,
            transition.after,
            transition.working_elapsed,
        );
        self.run_hook(transition.pane, transition.after, &agent);
        self.last.insert(transition.pane, (transition.after, now));

        let backend = match (&self.config.backend, attached) {
            (NotificationBackend::None, _) => return None,
            (NotificationBackend::Bell, true) => NotifyBackend::Bell,
            (NotificationBackend::Osc | NotificationBackend::Auto, true) => NotifyBackend::Osc,
            (NotificationBackend::Native | NotificationBackend::Auto, false) => {
                if let Err(error) = self.native.notify("muster", &body) {
                    tracing::warn!(%error, "native notification failed");
                }
                return None;
            }
            (NotificationBackend::Osc | NotificationBackend::Bell, false) => return None,
            (NotificationBackend::Native, true) => return None,
        };

        Some(NotificationMessage {
            pane: transition.pane,
            state: transition.after,
            agent,
            title: transition.title.clone(),
            body,
            backend,
        })
    }

    fn should_notify(&self, transition: &AgentTransition, now: Instant, attached: bool) -> bool {
        if !self.config.enabled {
            return false;
        }
        if attached && transition.focused && !self.config.focused_pane {
            return false;
        }
        if transition.before == transition.after {
            return false;
        }
        if !self
            .config
            .on
            .iter()
            .any(|state| state == &transition.after.to_string())
        {
            return false;
        }
        if transition.before == AgentState::Working
            && transition.working_elapsed < Duration::from_secs(self.config.min_working_secs)
        {
            return false;
        }
        !self
            .last
            .get(&transition.pane)
            .is_some_and(|(state, last)| {
                *state == transition.after
                    && now.saturating_duration_since(*last) < DUPLICATE_SUPPRESS_WINDOW
            })
    }

    fn run_hook(&self, pane: PaneId, state: AgentState, agent: &str) {
        let command = self
            .config
            .hooks
            .command
            .replace("{pane}", &pane.to_string())
            .replace("{state}", &state.to_string())
            .replace("{agent}", agent);
        if command.is_empty() {
            return;
        }
        tokio::spawn(async move {
            if let Err(error) = tokio::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(command)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                tracing::warn!(%error, "notification hook failed to spawn");
            }
        });
    }
}

fn format_notification_body(
    agent: &str,
    title: &str,
    state: AgentState,
    elapsed: Duration,
) -> String {
    format!("{agent} @ {title} — {state} ({})", format_elapsed(elapsed))
}

fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(target_os = "macos")]
fn send_native_notification(title: &str, body: &str) -> Result<()> {
    if mac_notification_sys::send_notification(title, None, body, None).is_ok() {
        return Ok(());
    }
    std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!(
            "display notification {:?} with title {:?}",
            body, title
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
        .map_err(ServerError::Io)
}

#[cfg(target_os = "linux")]
fn send_native_notification(title: &str, body: &str) -> Result<()> {
    notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .show()
        .map(|_| ())
        .map_err(|error| ServerError::Pty(error.to_string()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn send_native_notification(_title: &str, _body: &str) -> Result<()> {
    Err(ServerError::Pty(
        "native notifications are unsupported on this OS".to_string(),
    ))
}

struct PaneHost {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    term: TermEmulator,
    agent: AgentRuntime,
    cwd: Option<String>,
}

impl PaneHost {
    fn spawn(
        pane: PaneId,
        cols: u16,
        rows: u16,
        session_name: &str,
        tx: mpsc::UnboundedSender<Command>,
    ) -> Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(map_pty_error)?;

        let mut cmd = CommandBuilder::new(default_shell());
        // portable-pty は cwd 未指定だと $HOME で子プロセスを起動する。
        // tmux と同様に「セッション開始ディレクトリ」で pane を開く。
        if let Ok(dir) = std::env::current_dir() {
            cmd.cwd(dir);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("MUSTER", "1");
        cmd.env("MUSTER_PANE_ID", pane.to_string());
        cmd.env("MUSTER_SESSION", session_name);
        cmd.env(
            "MUSTER_SOCK",
            socket_path(session_name).to_string_lossy().to_string(),
        );

        let child = pair.slave.spawn_command(cmd).map_err(map_pty_error)?;
        let root_pid = child.process_id();
        let writer = pair.master.take_writer().map_err(map_pty_error)?;
        let reader = pair.master.try_clone_reader().map_err(map_pty_error)?;
        spawn_pty_reader(pane, reader, tx);

        Ok(Self {
            master: pair.master,
            child,
            writer,
            term: TermEmulator::new(cols.max(1), rows.max(1), SCROLLBACK_LINES),
            agent: AgentRuntime::new(root_pid),
            cwd: None,
        })
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(map_pty_error)?;
        self.term.resize(cols, rows);
        Ok(())
    }
}

struct SessionManager {
    session_name: String,
    session: Session,
    panes: HashMap<PaneId, PaneHost>,
    next_pane_id: u64,
    next_tab_id: u64,
    cols: u16,
    rows: u16,
    commands: mpsc::UnboundedSender<Command>,
    agent_profiles: Arc<AgentProfiles>,
    agent_queues: AgentQueues,
    jump_stack: Vec<(TabId, PaneId)>,
}

impl SessionManager {
    fn new(
        session_name: String,
        cols: u16,
        rows: u16,
        commands: mpsc::UnboundedSender<Command>,
        agent_profiles: Arc<AgentProfiles>,
    ) -> Result<Self> {
        let first_pane = PaneId::new(1);
        let first_tab = Tab {
            id: TabId::new(1),
            title: "1".to_string(),
            layout: LayoutTree::new(first_pane),
            focused: first_pane,
            zoomed: None,
        };
        let mut panes = HashMap::new();
        panes.insert(
            first_pane,
            PaneHost::spawn(
                first_pane,
                cols.max(1),
                rows.saturating_sub(1).max(1),
                &session_name,
                commands.clone(),
            )?,
        );
        Ok(Self {
            session_name,
            session: Session {
                tabs: vec![first_tab],
                active: 0,
            },
            panes,
            next_pane_id: 2,
            next_tab_id: 2,
            cols,
            rows,
            commands,
            agent_profiles,
            agent_queues: AgentQueues::default(),
            jump_stack: Vec::new(),
        })
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.session.tabs.get(self.session.active)
    }

    fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.session.tabs.get_mut(self.session.active)
    }

    fn focused_pane(&self) -> Option<PaneId> {
        self.active_tab().map(|tab| tab.focused)
    }

    fn attach(&mut self, cols: u16, rows: u16) -> Result<(LayoutView, Vec<PaneSnapshot>)> {
        self.cols = cols.max(1);
        self.rows = rows.max(2);
        self.apply_layout_sizes()?;
        Ok((self.layout_view(), self.snapshots()))
    }

    fn handle_input(&mut self, pane: PaneId, bytes: &[u8]) -> Result<()> {
        let host = self
            .panes
            .get_mut(&pane)
            .ok_or(ServerError::PaneNotFound(pane))?;
        host.writer.write_all(bytes)?;
        host.writer.flush()?;
        Ok(())
    }

    fn handle_output(&mut self, pane: PaneId, bytes: &[u8]) {
        if let Some(host) = self.panes.get_mut(&pane) {
            host.term.feed(bytes);
        }
    }

    /// Applies a semantic `agent.report`: highest-priority signal, always
    /// wins over output heuristics for a suppression window.
    fn apply_report(
        &mut self,
        pane: PaneId,
        state: AgentState,
        agent_name: Option<String>,
    ) -> Option<AgentTransition> {
        let focused = self.focused_pane() == Some(pane);
        let host = self.panes.get_mut(&pane)?;
        let before = host.agent.state();
        let working_elapsed = host.agent.state_elapsed();
        let changed = host.agent.apply_report(state, agent_name);
        let kind = host.agent.kind().clone();
        if let Some(new_state) = changed {
            self.agent_queues.note_transition(pane, before, new_state);
            return Some(AgentTransition {
                pane,
                before,
                after: new_state,
                kind,
                title: format!("pane {}", pane),
                working_elapsed,
                focused,
            });
        }
        None
    }

    /// Output-heuristic detection, run on every pane output chunk.
    fn detect_from_output(&mut self, pane: PaneId, bytes: &[u8]) -> Option<AgentTransition> {
        let profiles = Arc::clone(&self.agent_profiles);
        let focused = self.focused_pane() == Some(pane);
        let host = self.panes.get_mut(&pane)?;
        host.agent.note_output(bytes);
        let before = host.agent.state();
        let working_elapsed = host.agent.state_elapsed();
        let new_state = host.agent.apply_heuristic(&profiles)?;
        let kind = host.agent.kind().clone();
        self.agent_queues.note_transition(pane, before, new_state);
        Some(AgentTransition {
            pane,
            before,
            after: new_state,
            kind,
            title: format!("pane {}", pane),
            working_elapsed,
            focused,
        })
    }

    /// Quiet-output timeout fallback, run on every agent-detection tick.
    fn check_quiet_fallback(&mut self) -> Vec<AgentTransition> {
        let quiet_ms = self.agent_profiles.quiet_working_to_done_ms;
        let mut transitions = Vec::new();
        let focused_pane = self.focused_pane();
        for (&pane, host) in &mut self.panes {
            let before = host.agent.state();
            let working_elapsed = host.agent.state_elapsed();
            if let Some(new_state) = host.agent.apply_quiet_fallback(quiet_ms) {
                transitions.push(AgentTransition {
                    pane,
                    before,
                    after: new_state,
                    kind: host.agent.kind().clone(),
                    title: format!("pane {}", pane),
                    working_elapsed,
                    focused: focused_pane == Some(pane),
                });
            }
        }
        for transition in &transitions {
            self.agent_queues
                .note_transition(transition.pane, transition.before, transition.after);
        }
        transitions
    }

    /// Applies a `ps -axo pid=,ppid=,comm=` process scan: updates each
    /// pane's detected `AgentKind` and, for agents whose process just
    /// disappeared mid-turn, transitions Working/Blocked -> Done.
    /// Returns per-pane state changes plus whether anything (kind or state)
    /// changed at all, so the caller can decide whether to also refresh the
    /// full layout view (sidebar kind labels can change without a state
    /// transition).
    fn apply_process_scan(
        &mut self,
        ps_output: &str,
        cwd_by_pane: HashMap<PaneId, Option<String>>,
    ) -> (Vec<AgentTransition>, bool) {
        let profiles = Arc::clone(&self.agent_profiles);
        let mut transitions = Vec::new();
        let mut any_change = false;
        let focused_pane = self.focused_pane();
        for (&pane, host) in &mut self.panes {
            if let Some(cwd) = cwd_by_pane.get(&pane)
                && host.cwd.as_ref() != cwd.as_ref()
            {
                host.cwd.clone_from(cwd);
                any_change = true;
            }
            let Some(root_pid) = host.agent.root_pid else {
                continue;
            };
            let descendants = agent::find_descendants(ps_output, root_pid);
            let detected = agent::detect_agent_kind(&profiles, &descendants);
            let kind_before = host.agent.kind().clone();
            let before = host.agent.state();
            let working_elapsed = host.agent.state_elapsed();
            let new_state = host.agent.apply_process_kind(detected);
            if *host.agent.kind() != kind_before {
                any_change = true;
            }
            if let Some(after) = new_state {
                any_change = true;
                transitions.push(AgentTransition {
                    pane,
                    before,
                    after,
                    kind: host.agent.kind().clone(),
                    title: format!("pane {}", pane),
                    working_elapsed,
                    focused: focused_pane == Some(pane),
                });
            }
        }
        for transition in &transitions {
            self.agent_queues
                .note_transition(transition.pane, transition.before, transition.after);
        }
        (transitions, any_change)
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        self.cols = cols.max(1);
        self.rows = rows.max(2);
        self.apply_layout_sizes()
    }

    fn action(&mut self, action: ClientAction) -> Result<bool> {
        let result = if let Some(dir) = split_dir_from_action(&action) {
            self.split(dir).map(|_| false)
        } else {
            match action {
                ClientAction::ClosePane => {
                    self.close_focused_pane()?;
                    Ok(self.session.tabs.is_empty())
                }
                ClientAction::FocusDir { dir } => {
                    self.focus(dir);
                    Ok(false)
                }
                ClientAction::ResizeSplit { dir, delta_percent } => {
                    self.resize_split(dir, delta_percent)?;
                    Ok(false)
                }
                ClientAction::ZoomToggle => {
                    self.toggle_zoom()?;
                    Ok(false)
                }
                ClientAction::NewTab => {
                    self.clear_active_zoom();
                    self.new_tab()?;
                    Ok(false)
                }
                ClientAction::NextTab => {
                    if !self.session.tabs.is_empty() {
                        self.clear_active_zoom();
                        self.session.active = (self.session.active + 1) % self.session.tabs.len();
                        self.apply_layout_sizes()?;
                    }
                    Ok(false)
                }
                ClientAction::PrevTab => {
                    if !self.session.tabs.is_empty() {
                        self.clear_active_zoom();
                        self.session.active = (self.session.active + self.session.tabs.len() - 1)
                            % self.session.tabs.len();
                        self.apply_layout_sizes()?;
                    }
                    Ok(false)
                }
                ClientAction::Detach => Ok(false),
                ClientAction::KillServer => Ok(true),
                ClientAction::SplitH | ClientAction::SplitV => Ok(false),
                ClientAction::JumpNextDone => {
                    self.jump_to_queue_front(true)?;
                    Ok(false)
                }
                ClientAction::JumpNextBlocked => {
                    self.jump_to_queue_front(false)?;
                    Ok(false)
                }
                ClientAction::JumpBack => {
                    self.jump_back()?;
                    Ok(false)
                }
            }
        };
        if result.is_ok() {
            // Landing focus on a done/blocked pane (via jump or plain
            // navigation) marks it as read.
            self.dequeue_focused();
        }
        result
    }

    /// Jumps to the tab/pane at the front of the done (or blocked) queue,
    /// recording the jump source for `jump_back`. Stale queue entries
    /// (pane closed since being queued) are discarded and the next entry is
    /// tried. A no-op (queue already empty) leaves focus untouched.
    fn jump_to_queue_front(&mut self, done: bool) -> Result<()> {
        loop {
            let front = if done {
                self.agent_queues.done.front().copied()
            } else {
                self.agent_queues.blocked.front().copied()
            };
            let Some(pane) = front else {
                return Ok(());
            };
            if self.pane_tab_index(pane).is_some() {
                self.record_jump_source();
                self.jump_to_pane(pane);
                return self.apply_layout_sizes();
            }
            if done {
                self.agent_queues.done.pop_front();
            } else {
                self.agent_queues.blocked.pop_front();
            }
        }
    }

    /// Pops the jump-back history stack until it finds a still-live
    /// (tab, pane) to restore focus to.
    fn jump_back(&mut self) -> Result<()> {
        while let Some((tab_id, pane)) = self.jump_stack.pop() {
            let Some(index) = self.session.tabs.iter().position(|tab| tab.id == tab_id) else {
                continue;
            };
            if !self.session.tabs[index].layout.contains(pane) {
                continue;
            }
            self.clear_active_zoom();
            self.session.active = index;
            if let Some(tab) = self.session.tabs.get_mut(index) {
                tab.clear_zoom();
                tab.focused = pane;
            }
            return self.apply_layout_sizes();
        }
        Ok(())
    }

    fn pane_tab_index(&self, pane: PaneId) -> Option<usize> {
        self.session
            .tabs
            .iter()
            .position(|tab| tab.layout.contains(pane))
    }

    fn jump_to_pane(&mut self, pane: PaneId) {
        if let Some(index) = self.pane_tab_index(pane) {
            self.clear_active_zoom();
            self.session.active = index;
            if let Some(tab) = self.session.tabs.get_mut(index) {
                tab.clear_zoom();
                tab.focused = pane;
            }
        }
    }

    /// Records the current (tab, pane) on the jump-back history stack
    /// (bounded depth, no duplicate consecutive entries).
    fn record_jump_source(&mut self) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let entry = (tab.id, tab.focused);
        if self.jump_stack.last() == Some(&entry) {
            return;
        }
        self.jump_stack.push(entry);
        if self.jump_stack.len() > JUMP_STACK_DEPTH {
            self.jump_stack.remove(0);
        }
    }

    /// Removes the currently-focused pane from both unread queues (it has
    /// just been "read").
    fn dequeue_focused(&mut self) {
        if let Some(pane) = self.focused_pane() {
            self.agent_queues.dequeue_focused(pane);
        }
    }

    fn split(&mut self, dir: SplitDir) -> Result<()> {
        let Some(focused) = self.focused_pane() else {
            return Ok(());
        };
        let new_pane = self.alloc_pane_id();
        let host = PaneHost::spawn(new_pane, 80, 24, &self.session_name, self.commands.clone())?;
        let new_pane = {
            let Some(tab) = self.active_tab_mut() else {
                return Ok(());
            };
            if !tab.layout.split(focused, dir, new_pane) {
                return Ok(());
            }
            tab.focused = new_pane;
            tab.clear_zoom();
            new_pane
        };
        let previous = self.panes.insert(new_pane, host);
        debug_assert!(previous.is_none(), "pane id collision: {new_pane}");
        self.apply_layout_sizes()?;
        Ok(())
    }

    fn close_focused_pane(&mut self) -> Result<()> {
        let Some(focused) = self.focused_pane() else {
            return Ok(());
        };
        self.remove_pane(focused);
        let active = self.session.active;
        let remove_tab = if let Some(tab) = self.session.tabs.get_mut(active) {
            tab.clear_zoom();
            if let Some(next_focus) = tab.layout.close(focused) {
                tab.focused = next_focus;
                false
            } else {
                true
            }
        } else {
            false
        };
        if remove_tab {
            self.session.tabs.remove(active);
            if self.session.active >= self.session.tabs.len() {
                self.session.active = self.session.tabs.len().saturating_sub(1);
            }
        }
        self.apply_layout_sizes()?;
        Ok(())
    }

    fn focus(&mut self, dir: FocusDir) {
        let area = self.layout_area();
        if let Some(tab) = self.active_tab_mut()
            && tab.zoomed.is_none()
            && let Some(next) = tab.layout.neighbor(tab.focused, dir, area)
        {
            tab.focused = next;
        }
    }

    fn resize_split(&mut self, dir: FocusDir, delta_percent: u16) -> Result<()> {
        let delta = f32::from(delta_percent) / 100.0;
        if let Some(tab) = self.active_tab_mut() {
            tab.layout.resize_ratio(tab.focused, dir, delta);
        }
        self.apply_layout_sizes()
    }

    fn toggle_zoom(&mut self) -> Result<()> {
        if let Some(tab) = self.active_tab_mut() {
            tab.toggle_zoom();
        }
        self.apply_layout_sizes()
    }

    fn clear_active_zoom(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.clear_zoom();
        }
    }

    fn new_tab(&mut self) -> Result<()> {
        let tab_id = TabId::new(self.next_tab_id);
        self.next_tab_id = self.next_tab_id.saturating_add(1);
        let pane = self.alloc_pane_id();
        let previous = self.panes.insert(
            pane,
            PaneHost::spawn(pane, 80, 24, &self.session_name, self.commands.clone())?,
        );
        debug_assert!(previous.is_none(), "pane id collision: {pane}");
        self.session.tabs.push(Tab {
            id: tab_id,
            title: tab_id.to_string(),
            layout: LayoutTree::new(pane),
            focused: pane,
            zoomed: None,
        });
        self.session.active = self.session.tabs.len().saturating_sub(1);
        self.apply_layout_sizes()
    }

    fn pane_exited(&mut self, pane: PaneId) -> Result<bool> {
        self.remove_pane(pane);
        let mut remove_tab = None;
        for (index, tab) in self.session.tabs.iter_mut().enumerate() {
            if !tab.layout.contains(pane) {
                continue;
            }
            if let Some(next_focus) = tab.layout.close(pane) {
                tab.focused = next_focus;
                tab.clear_missing_zoom();
            } else {
                remove_tab = Some(index);
            }
            break;
        }
        if let Some(index) = remove_tab {
            self.session.tabs.remove(index);
            if index < self.session.active {
                self.session.active = self.session.active.saturating_sub(1);
            } else if self.session.active >= self.session.tabs.len() {
                self.session.active = self.session.tabs.len().saturating_sub(1);
            }
        }
        self.apply_layout_sizes()?;
        Ok(self.panes.is_empty() || self.session.tabs.is_empty())
    }

    fn alloc_pane_id(&mut self) -> PaneId {
        let pane = PaneId::new(self.next_pane_id);
        self.next_pane_id = self.next_pane_id.saturating_add(1);
        pane
    }

    fn remove_pane(&mut self, pane: PaneId) {
        if let Some(mut host) = self.panes.remove(&pane) {
            let _ = host.child.kill();
        }
        self.agent_queues.remove_pane(pane);
        self.jump_stack.retain(|(_, candidate)| *candidate != pane);
    }

    fn apply_layout_sizes(&mut self) -> Result<()> {
        let rects = self
            .active_tab()
            .map(|tab| tab.compute_rects(self.layout_area()))
            .unwrap_or_default();
        for (pane, rect) in rects {
            if let Some(host) = self.panes.get_mut(&pane) {
                host.resize(rect.width.max(1), rect.height.max(1))?;
            }
        }
        Ok(())
    }

    fn agent_info(&self, pane: PaneId) -> AgentInfo {
        self.panes
            .get(&pane)
            .map(|host| host.agent.info(std::time::Instant::now()))
            .unwrap_or_default()
    }

    fn pane_cwd(&self, pane: PaneId) -> Option<String> {
        self.panes.get(&pane).and_then(|host| host.cwd.clone())
    }

    fn pane_root_pids(&self) -> Vec<(PaneId, u32)> {
        self.panes
            .iter()
            .filter_map(|(&pane, host)| host.agent.root_pid.map(|pid| (pane, pid)))
            .collect()
    }

    fn layout_view(&self) -> LayoutView {
        let active = self.session.active;
        let tabs = self
            .session
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| TabView {
                id: tab.id,
                title: tab.title.clone(),
                active: index == active,
                panes: tab
                    .layout
                    .panes()
                    .into_iter()
                    .map(|pane| PaneAgentView {
                        pane,
                        agent: self.agent_info(pane),
                    })
                    .collect(),
            })
            .collect::<Vec<_>>();
        let focused = self.focused_pane().unwrap_or_else(|| PaneId::new(0));
        let zoomed = self
            .active_tab()
            .and_then(|tab| tab.zoomed.filter(|pane| tab.layout.contains(*pane)));
        let panes = self
            .active_tab()
            .map(|tab| {
                tab.compute_rects(self.layout_area())
                    .into_iter()
                    .map(|(pane, rect)| PaneRect {
                        pane,
                        rect,
                        focused: pane == tab.focused,
                        agent: self.agent_info(pane),
                        cwd: self.pane_cwd(pane),
                    })
                    .collect()
            })
            .unwrap_or_default();
        LayoutView {
            session: self.session_name.clone(),
            tabs,
            active,
            panes,
            focused,
            zoomed,
            unread_done: self.agent_queues.done.len(),
            unread_blocked: self.agent_queues.blocked.len(),
        }
    }

    fn snapshots(&self) -> Vec<PaneSnapshot> {
        self.active_tab()
            .map(|tab| tab.layout.panes())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|pane| {
                self.panes.get(&pane).map(|host| PaneSnapshot {
                    pane,
                    snapshot: host.term.snapshot(),
                    app_cursor_keys: host.term.app_cursor_keys(),
                    cursor: host.term.snapshot().cursor,
                })
            })
            .collect()
    }

    fn layout_area(&self) -> Rect {
        Rect::new(0, 0, self.cols.max(1), self.rows.saturating_sub(1).max(1))
    }
}

pub async fn run_server(session: String) -> Result<()> {
    ignore_sighup();
    let path = socket_path(&session);
    prepare_socket(&path)?;
    let listener = UnixListener::bind(&path)?;
    let _socket_guard = SocketFileGuard::new(path.clone());
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, _) = broadcast::channel::<Event>(256);
    let clients: ActiveClient = Arc::new(Mutex::new(None));
    let loaded_config = muster_keys::load_config();
    for warning in &loaded_config.warnings {
        tracing::warn!(
            entry = warning.entry.as_deref().unwrap_or("<config>"),
            message = %warning.message,
            "config warning"
        );
    }
    let mut notifier = Notifier::new(loaded_config.notifications, Arc::new(SystemNativeNotifier));

    let (agent_profiles, agent_warnings) = agent::load_agent_profiles();
    for warning in &agent_warnings {
        tracing::warn!(%warning, "agent profile warning");
    }
    let agent_profiles = Arc::new(agent_profiles);

    let manager = Arc::new(Mutex::new(SessionManager::new(
        session.clone(),
        80,
        24,
        cmd_tx.clone(),
        Arc::clone(&agent_profiles),
    )?));

    let accept_manager = Arc::clone(&manager);
    let accept_events = event_tx.clone();
    let accept_clients = Arc::clone(&clients);
    let accept_tx = cmd_tx.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let rx = accept_events.subscribe();
            tokio::spawn(handle_client(
                stream,
                Arc::clone(&accept_manager),
                accept_tx.clone(),
                rx,
                Arc::clone(&accept_clients),
            ));
        }
    });

    let agent_tick_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(AGENT_TICK_INTERVAL);
        loop {
            interval.tick().await;
            if agent_tick_tx.send(Command::AgentTick).is_err() {
                break;
            }
        }
    });

    let mut shutdown = false;
    while let Some(command) = cmd_rx.recv().await {
        match command {
            Command::Attach {
                conn_id,
                cols,
                rows,
            } => match manager.lock().expect("manager lock").attach(cols, rows) {
                Ok((layout, snapshots)) => {
                    let _ = event_tx.send(Event::AttachSnapshot {
                        conn_id,
                        layout,
                        snapshots,
                    });
                }
                Err(error) => tracing::warn!(%error, "attach failed"),
            },
            Command::Resync { conn_id } => {
                let guard = manager.lock().expect("manager lock");
                let _ = event_tx.send(Event::ResyncSnapshot {
                    conn_id,
                    layout: guard.layout_view(),
                    snapshots: guard.snapshots(),
                });
            }
            Command::Input { pane, bytes } => {
                if let Err(error) = manager
                    .lock()
                    .expect("manager lock")
                    .handle_input(pane, &bytes)
                {
                    tracing::warn!(%error, %pane, "input failed");
                }
            }
            Command::Resize { cols, rows } => {
                match manager.lock().expect("manager lock").resize(cols, rows) {
                    Ok(()) => {
                        let _ = event_tx.send(Event::LayoutChanged);
                    }
                    Err(error) => tracing::warn!(%error, "resize failed"),
                }
            }
            Command::Action(action) => {
                if matches!(action, ClientAction::Detach) {
                    close_active_client(&clients);
                    continue;
                }
                match manager.lock().expect("manager lock").action(action) {
                    Ok(should_shutdown) => {
                        let _ = event_tx.send(Event::LayoutChanged);
                        if should_shutdown {
                            shutdown = true;
                            break;
                        }
                    }
                    Err(error) => tracing::warn!(%error, "action failed"),
                }
            }
            Command::PaneOutput { pane, bytes } => {
                let agent_change = {
                    let mut guard = manager.lock().expect("manager lock");
                    guard.handle_output(pane, &bytes);
                    guard.detect_from_output(pane, &bytes)
                };
                let _ = event_tx.send(Event::PaneOutput { pane, bytes });
                if let Some(transition) = agent_change {
                    let _ = event_tx.send(Event::AgentStateChanged {
                        pane,
                        state: transition.after,
                        kind: transition.kind.clone(),
                    });
                    emit_notification(&mut notifier, &clients, &event_tx, &transition);
                    let _ = event_tx.send(Event::LayoutChanged);
                }
            }
            Command::PaneExited { pane } => {
                match manager.lock().expect("manager lock").pane_exited(pane) {
                    Ok(should_shutdown) => {
                        let _ = event_tx.send(Event::PaneExited { pane });
                        let _ = event_tx.send(Event::LayoutChanged);
                        if should_shutdown {
                            shutdown = true;
                            break;
                        }
                    }
                    Err(error) => tracing::warn!(%error, %pane, "pane exit handling failed"),
                }
            }
            Command::AgentReport {
                pane,
                state,
                agent_name,
            } => {
                let change = manager
                    .lock()
                    .expect("manager lock")
                    .apply_report(pane, state, agent_name);
                if let Some(transition) = change {
                    let _ = event_tx.send(Event::AgentStateChanged {
                        pane,
                        state: transition.after,
                        kind: transition.kind.clone(),
                    });
                    emit_notification(&mut notifier, &clients, &event_tx, &transition);
                    let _ = event_tx.send(Event::LayoutChanged);
                }
            }
            Command::AgentTick => {
                let changes = manager.lock().expect("manager lock").check_quiet_fallback();
                if !changes.is_empty() {
                    for transition in changes {
                        let _ = event_tx.send(Event::AgentStateChanged {
                            pane: transition.pane,
                            state: transition.after,
                            kind: transition.kind.clone(),
                        });
                        emit_notification(&mut notifier, &clients, &event_tx, &transition);
                    }
                    let _ = event_tx.send(Event::LayoutChanged);
                }

                let scan_tx = cmd_tx.clone();
                let pane_roots = manager.lock().expect("manager lock").pane_root_pids();
                tokio::spawn(async move {
                    if let Ok(output) = tokio::process::Command::new("ps")
                        .args(["-axo", "pid=,ppid=,comm="])
                        .output()
                        .await
                    {
                        let ps_output = String::from_utf8_lossy(&output.stdout).into_owned();
                        let cwd_by_pane = collect_pane_cwds(&ps_output, pane_roots).await;
                        let _ = scan_tx.send(Command::ProcessScan {
                            ps_output,
                            cwd_by_pane,
                        });
                    }
                });
            }
            Command::ProcessScan {
                ps_output,
                cwd_by_pane,
            } => {
                let (changes, any_change) = manager
                    .lock()
                    .expect("manager lock")
                    .apply_process_scan(&ps_output, cwd_by_pane);
                for transition in changes {
                    let _ = event_tx.send(Event::AgentStateChanged {
                        pane: transition.pane,
                        state: transition.after,
                        kind: transition.kind.clone(),
                    });
                    emit_notification(&mut notifier, &clients, &event_tx, &transition);
                }
                if any_change {
                    let _ = event_tx.send(Event::LayoutChanged);
                }
            }
        }
    }

    if shutdown {
        let _ = event_tx.send(Event::ServerShutdown);
        // broadcast の転送タスク任せだとプロセス終了とのレースで client に届かない
        // ことがあるため、active client へ直接 enqueue し、writer の flush 猶予を
        // 置いてから接続を閉じる(client はこれを受けて無言で正常終了する)。
        if let Some((_, tx)) = clients.lock().expect("client lock").as_ref() {
            let _ = tx.send(ServerMsg::ServerShutdown);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    close_active_client(&clients);
    Ok(())
}

async fn handle_client(
    stream: UnixStream,
    manager: Arc<Mutex<SessionManager>>,
    commands: mpsc::UnboundedSender<Command>,
    mut events: broadcast::Receiver<Event>,
    clients: ActiveClient,
) -> Result<()> {
    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ServerMsg>();

    let writer_task = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let should_break = matches!(
                message,
                ServerMsg::ServerShutdown | ServerMsg::ClientDetached { .. }
            );
            let line = to_line(&message)?;
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await?;
            if should_break {
                break;
            }
        }
        Ok::<(), ServerError>(())
    });

    let event_tx = out_tx.clone();
    let event_manager = Arc::clone(&manager);
    let event_commands = commands.clone();
    let event_task = tokio::spawn(async move {
        let mut attached = false;
        loop {
            match events.recv().await {
                Ok(Event::AttachSnapshot {
                    conn_id: event_conn_id,
                    layout,
                    snapshots,
                }) if event_conn_id == conn_id => {
                    attached = true;
                    let _ = event_tx.send(ServerMsg::AttachOk {
                        session: layout.session.clone(),
                        layout,
                        snapshots,
                    });
                }
                Ok(Event::ResyncSnapshot {
                    conn_id: event_conn_id,
                    layout,
                    snapshots,
                }) if event_conn_id == conn_id && attached => {
                    let _ = event_tx.send(ServerMsg::LayoutChanged {
                        layout,
                        new_snapshots: snapshots,
                    });
                }
                Ok(Event::PaneOutput { pane, bytes }) => {
                    if attached {
                        let _ = event_tx.send(ServerMsg::Output {
                            pane,
                            bytes_b64: encode_bytes(&bytes),
                        });
                    }
                }
                Ok(Event::LayoutChanged) => {
                    if attached {
                        let guard = event_manager.lock().expect("manager lock");
                        let _ = event_tx.send(ServerMsg::LayoutChanged {
                            layout: guard.layout_view(),
                            new_snapshots: guard.snapshots(),
                        });
                    }
                }
                Ok(Event::PaneExited { pane }) => {
                    if attached {
                        let _ = event_tx.send(ServerMsg::PaneExited { pane });
                    }
                }
                Ok(Event::AgentStateChanged { pane, state, kind }) => {
                    if attached {
                        let _ = event_tx.send(ServerMsg::AgentStateChanged { pane, state, kind });
                    }
                }
                Ok(Event::Notify(message)) => {
                    if attached {
                        let _ = event_tx.send(ServerMsg::Notify {
                            pane: message.pane,
                            state: message.state,
                            agent: message.agent,
                            title: message.title,
                            body: message.body,
                            backend: message.backend,
                        });
                    }
                }
                Ok(Event::ServerShutdown) => {
                    let _ = event_tx.send(ServerMsg::ServerShutdown);
                    break;
                }
                Ok(Event::AttachSnapshot { .. } | Event::ResyncSnapshot { .. }) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, conn_id, "client event stream lagged");
                    let _ = event_commands.send(Command::Resync { conn_id });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let result = loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break Ok(()),
            Err(error) => break Err(ServerError::Io(error)),
        };
        let request = match request_from_line(&line) {
            Ok(request) => request,
            Err(error) => break Err(ServerError::Proto(error)),
        };
        match request {
            Request::Attach { cols, rows } => {
                replace_client(&clients, Some(out_tx.clone()), conn_id);
                if commands
                    .send(Command::Attach {
                        conn_id,
                        cols,
                        rows,
                    })
                    .is_err()
                {
                    break Err(ServerError::ChannelClosed);
                }
            }
            Request::Input { pane, bytes_b64 } => {
                let bytes = match decode_bytes(&bytes_b64) {
                    Ok(bytes) => bytes,
                    Err(error) => break Err(ServerError::Proto(error)),
                };
                if commands.send(Command::Input { pane, bytes }).is_err() {
                    break Err(ServerError::ChannelClosed);
                }
            }
            Request::Resize { cols, rows } => {
                if commands.send(Command::Resize { cols, rows }).is_err() {
                    break Err(ServerError::ChannelClosed);
                }
            }
            Request::Action { action } => {
                if commands.send(Command::Action(action)).is_err() {
                    break Err(ServerError::ChannelClosed);
                }
            }
            Request::AgentReport { pane, state, agent } => {
                if commands
                    .send(Command::AgentReport {
                        pane,
                        state,
                        agent_name: agent,
                    })
                    .is_err()
                {
                    break Err(ServerError::ChannelClosed);
                }
            }
        }
    };

    clear_client(&clients, conn_id);
    event_task.abort();
    writer_task.abort();
    result
}

fn spawn_pty_reader(
    pane: PaneId,
    mut reader: Box<dyn Read + Send>,
    tx: mpsc::UnboundedSender<Command>,
) {
    tokio::task::spawn_blocking(move || {
        let mut buf = [0_u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Command::PaneExited { pane });
                    break;
                }
                Ok(n) => {
                    if tx
                        .send(Command::PaneOutput {
                            pane,
                            bytes: buf[..n].to_vec(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
}

fn prepare_socket(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                return Err(ServerError::Io(std::io::Error::new(
                    ErrorKind::AddrInUse,
                    format!("server already running at {}", path.display()),
                )));
            }
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(ServerError::Io(error)),
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

struct SocketFileGuard {
    path: PathBuf,
}

impl SocketFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn replace_client(
    clients: &ActiveClient,
    next: Option<mpsc::UnboundedSender<ServerMsg>>,
    conn_id: u64,
) {
    let mut guard = clients.lock().expect("client lock");
    if let Some((old_conn_id, old_tx)) = guard.take()
        && old_conn_id != conn_id
    {
        let _ = old_tx.send(ServerMsg::ClientDetached {
            reason: "another client attached".to_string(),
        });
    }
    *guard = next.map(|tx| (conn_id, tx));
}

fn clear_client(clients: &ActiveClient, conn_id: u64) {
    let mut guard = clients.lock().expect("client lock");
    if guard
        .as_ref()
        .is_some_and(|(active_conn_id, _)| *active_conn_id == conn_id)
    {
        *guard = None;
    }
}

fn close_active_client(clients: &ActiveClient) {
    if let Some((_, tx)) = clients.lock().expect("client lock").take() {
        let _ = tx.send(ServerMsg::ClientDetached {
            reason: "detached".to_string(),
        });
    }
}

fn emit_notification(
    notifier: &mut Notifier,
    clients: &ActiveClient,
    event_tx: &broadcast::Sender<Event>,
    transition: &AgentTransition,
) {
    let attached = clients.lock().expect("client lock").is_some();
    if let Some(message) = notifier.notify_transition(transition, attached) {
        let _ = event_tx.send(Event::Notify(message));
    }
}

async fn collect_pane_cwds(
    ps_output: &str,
    pane_roots: Vec<(PaneId, u32)>,
) -> HashMap<PaneId, Option<String>> {
    let mut result = HashMap::new();
    for (pane, root_pid) in pane_roots {
        let pid = foreground_pid_from_ps(ps_output, root_pid).unwrap_or(root_pid);
        result.insert(pane, lsof_cwd(pid).await);
    }
    result
}

async fn lsof_cwd(pid: u32) -> Option<String> {
    let output = tokio::process::Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_lsof_cwd(&String::from_utf8_lossy(&output.stdout))
}

fn parse_lsof_cwd(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .find(|path| !path.is_empty())
        .map(ToOwned::to_owned)
}

fn foreground_pid_from_ps(ps_output: &str, root: u32) -> Option<u32> {
    let mut children = HashMap::<u32, Vec<u32>>::new();
    for line in ps_output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
    }

    let mut candidate = None;
    let mut stack = vec![(root, 0_usize)];
    let mut visited = std::collections::HashSet::new();
    let mut best_depth = 0_usize;
    while let Some((pid, depth)) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if depth >= best_depth {
            candidate = Some(pid);
            best_depth = depth;
        }
        if let Some(kids) = children.get(&pid) {
            for child in kids {
                stack.push((*child, depth + 1));
            }
        }
    }
    candidate
}

pub fn session_socket_path(session: &str) -> PathBuf {
    socket_path(session)
}

fn default_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string())
}

fn map_pty_error(error: impl std::fmt::Display) -> ServerError {
    ServerError::Pty(error.to_string())
}

#[cfg(unix)]
fn ignore_sighup() {
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

#[cfg(not(unix))]
fn ignore_sighup() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct RecordingNative {
        calls: StdMutex<Vec<(String, String)>>,
    }

    impl NativeNotifier for RecordingNative {
        fn notify(&self, title: &str, body: &str) -> Result<()> {
            self.calls
                .lock()
                .expect("calls lock")
                .push((title.to_string(), body.to_string()));
            Ok(())
        }
    }

    fn transition(before: AgentState, after: AgentState, elapsed: Duration) -> AgentTransition {
        AgentTransition {
            pane: PaneId::new(1),
            before,
            after,
            kind: AgentKind::Claude,
            title: "pane 1".to_string(),
            working_elapsed: elapsed,
            focused: false,
        }
    }

    fn make_notifier(config: NotificationConfig, native: Arc<RecordingNative>) -> Notifier {
        Notifier::new(config, native)
    }

    #[test]
    fn formats_elapsed_and_notification_body() {
        assert_eq!(format_elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(format_elapsed(Duration::from_secs(252)), "4m12s");
        assert_eq!(format_elapsed(Duration::from_secs(3720)), "1h2m");
        assert_eq!(
            format_notification_body(
                "claude",
                "pane 2",
                AgentState::Done,
                Duration::from_secs(252),
            ),
            "claude @ pane 2 — done (4m12s)"
        );
    }

    #[test]
    fn attach_uses_client_notify_and_detach_uses_native() {
        let native = Arc::new(RecordingNative::default());
        let mut notifier = make_notifier(NotificationConfig::default(), Arc::clone(&native));
        let event = transition(
            AgentState::Working,
            AgentState::Done,
            Duration::from_secs(12),
        );

        let message = notifier
            .notify_transition(&event, true)
            .expect("client notify");
        assert_eq!(message.backend, NotifyBackend::Osc);
        assert!(native.calls.lock().expect("calls lock").is_empty());

        let event = AgentTransition {
            pane: PaneId::new(2),
            ..event
        };
        assert!(notifier.notify_transition(&event, false).is_none());
        assert_eq!(native.calls.lock().expect("calls lock").len(), 1);
    }

    #[test]
    fn policy_filters_on_min_focused_and_duplicates() {
        let native = Arc::new(RecordingNative::default());
        let mut config = NotificationConfig {
            min_working_secs: 10,
            ..NotificationConfig::default()
        };
        let mut notifier = make_notifier(config.clone(), Arc::clone(&native));
        assert!(
            notifier
                .notify_transition(
                    &transition(
                        AgentState::Working,
                        AgentState::Done,
                        Duration::from_secs(9)
                    ),
                    true,
                )
                .is_none()
        );

        config.on = vec!["blocked".to_string()];
        let mut notifier = make_notifier(config, Arc::clone(&native));
        assert!(
            notifier
                .notify_transition(
                    &transition(
                        AgentState::Working,
                        AgentState::Done,
                        Duration::from_secs(11)
                    ),
                    true,
                )
                .is_none()
        );

        let mut event = transition(
            AgentState::Working,
            AgentState::Done,
            Duration::from_secs(11),
        );
        event.focused = true;
        let mut notifier = make_notifier(NotificationConfig::default(), native);
        assert!(notifier.notify_transition(&event, true).is_none());

        event.focused = false;
        assert!(notifier.notify_transition(&event, true).is_some());
        assert!(notifier.notify_transition(&event, true).is_none());
    }

    #[test]
    fn focused_policy_only_suppresses_attached_client_notifications() {
        let native = Arc::new(RecordingNative::default());
        let mut event = transition(
            AgentState::Working,
            AgentState::Done,
            Duration::from_secs(11),
        );
        event.focused = true;
        let mut notifier = make_notifier(NotificationConfig::default(), Arc::clone(&native));
        assert!(notifier.notify_transition(&event, false).is_none());
        assert_eq!(native.calls.lock().expect("calls lock").len(), 1);
    }

    #[test]
    fn parses_lsof_cwd_name_field() {
        assert_eq!(
            parse_lsof_cwd("p123\nn/Users/alice/project\n"),
            Some("/Users/alice/project".to_string())
        );
        assert_eq!(parse_lsof_cwd("p123\nfcwd\n"), None);
        assert_eq!(parse_lsof_cwd("p123\nn\n"), None);
    }

    #[test]
    fn foreground_pid_prefers_deepest_descendant() {
        let ps_output = "\
            100 1 zsh\n\
            101 100 vim\n\
            102 101 sh\n\
            200 1 other\n";
        assert_eq!(foreground_pid_from_ps(ps_output, 100), Some(102));
        assert_eq!(foreground_pid_from_ps(ps_output, 200), Some(200));
        assert_eq!(foreground_pid_from_ps("malformed\n", 999), Some(999));
    }

    #[test]
    fn bell_backend_uses_client_bell() {
        let native = Arc::new(RecordingNative::default());
        let config = NotificationConfig {
            backend: NotificationBackend::Bell,
            ..NotificationConfig::default()
        };
        let mut notifier = make_notifier(config, native);
        let message = notifier
            .notify_transition(
                &transition(
                    AgentState::Working,
                    AgentState::Done,
                    Duration::from_secs(11),
                ),
                true,
            )
            .expect("client notify");
        assert_eq!(message.backend, NotifyBackend::Bell);
    }

    #[tokio::test]
    async fn hook_command_replaces_fields() {
        let native = Arc::new(RecordingNative::default());
        let path = std::env::temp_dir().join(format!(
            "mst-hook-{}-{}.txt",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let config = NotificationConfig {
            backend: NotificationBackend::None,
            hooks: muster_keys::NotificationHooks {
                command: format!(
                    "printf '%s:%s:%s' '{{pane}}' '{{state}}' '{{agent}}' > {}",
                    path.display()
                ),
            },
            ..NotificationConfig::default()
        };
        let mut notifier = make_notifier(config, native);
        assert!(
            notifier
                .notify_transition(
                    &transition(
                        AgentState::Working,
                        AgentState::Done,
                        Duration::from_secs(11)
                    ),
                    true,
                )
                .is_none()
        );

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if let Ok(contents) = fs::read_to_string(&path) {
                assert_eq!(contents, "1:done:claude");
                let _ = fs::remove_file(&path);
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("hook did not write {}", path.display());
    }
}
