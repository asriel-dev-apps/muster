use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use muster_proto::{
    ClientAction, Request, ServerMsg, decode_bytes, encode_bytes, server_msg_from_line, to_line,
};
use muster_term::GridSnapshot;

static SOCKET_PROBE_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn muster() -> &'static str {
    env!("CARGO_BIN_EXE_muster")
}

#[test]
fn server_restores_snapshot_after_disconnect() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("restore");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let attach = client.attach(80, 24);
    let pane = match attach {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    client.send(&Request::Input {
        pane,
        bytes_b64: encode_bytes(b"echo hi\r"),
    });
    let output = client.read_output_containing("hi", Duration::from_secs(5));
    assert!(output.contains("hi"), "{output:?}");
    drop(client);

    let mut reattached = RawClient::connect(&env.socket);
    let attach = reattached.attach(80, 24);
    let snapshot_text = match attach {
        ServerMsg::AttachOk { snapshots, .. } => snapshots
            .iter()
            .map(|snapshot| snapshot_text(&snapshot.snapshot))
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("expected attach ok, got {other:?}"),
    };
    assert!(snapshot_text.contains("hi"), "{snapshot_text}");

    reattached.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
    assert!(
        !env.socket.exists(),
        "socket should be removed: {}",
        env.socket.display()
    );
}

#[test]
fn server_layout_actions_update_layout() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("layout");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let attach = client.attach(100, 30);
    let first_pane = match attach {
        ServerMsg::AttachOk { layout, .. } => {
            assert_eq!(layout.panes.len(), 1);
            layout.focused
        }
        other => panic!("expected attach ok, got {other:?}"),
    };

    client.send(&Request::Action {
        action: ClientAction::SplitH,
    });
    let split_layout =
        client.read_layout_until(Duration::from_secs(5), |layout| layout.panes.len() == 2);
    assert_eq!(split_layout.panes.len(), 2);
    assert_ne!(split_layout.focused, first_pane);

    client.send(&Request::Action {
        action: ClientAction::FocusDir {
            dir: muster_core::FocusDir::Left,
        },
    });
    let focused_left = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.focused == first_pane
    });
    assert_eq!(focused_left.focused, first_pane);

    client.send(&Request::Action {
        action: ClientAction::ClosePane,
    });
    let closed_layout =
        client.read_layout_until(Duration::from_secs(5), |layout| layout.panes.len() == 1);
    assert_eq!(closed_layout.panes.len(), 1);

    client.send(&Request::Action {
        action: ClientAction::NewTab,
    });
    let new_tab = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 2 && layout.active == 1
    });
    assert_eq!(new_tab.tabs.len(), 2);
    assert_eq!(new_tab.active, 1);

    client.send(&Request::Action {
        action: ClientAction::PrevTab,
    });
    let prev_tab = client.read_layout_until(Duration::from_secs(5), |layout| layout.active == 0);
    assert_eq!(prev_tab.active, 0);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn server_zoom_toggle_updates_layout_view() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("zoom");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let attach = client.attach(100, 30);
    match attach {
        ServerMsg::AttachOk { layout, .. } => {
            assert_eq!(layout.panes.len(), 1);
            assert_eq!(layout.zoomed, None);
        }
        other => panic!("expected attach ok, got {other:?}"),
    }

    client.send(&Request::Action {
        action: ClientAction::SplitH,
    });
    let split = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.panes.len() == 2 && layout.zoomed.is_none()
    });
    let focused = split.focused;

    client.send(&Request::Action {
        action: ClientAction::ZoomToggle,
    });
    let zoomed = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.panes.len() == 1 && layout.zoomed == Some(focused)
    });
    assert_eq!(zoomed.focused, focused);
    assert_eq!(zoomed.panes[0].rect, muster_core::Rect::new(0, 0, 100, 29));

    client.send(&Request::Action {
        action: ClientAction::ZoomToggle,
    });
    let unzoomed = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.panes.len() == 2 && layout.zoomed.is_none()
    });
    assert_eq!(unzoomed.focused, focused);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn server_resize_split_updates_layout_view() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("resize");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    client.attach(100, 30);

    client.send(&Request::Action {
        action: ClientAction::SplitH,
    });
    let split = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.panes.len() == 2
            && rect_for(layout, layout.panes[0].pane).width == 50
            && rect_for(layout, layout.panes[1].pane).width == 50
    });
    let left_pane = split
        .panes
        .iter()
        .find(|pane| pane.rect.x == 0)
        .map(|pane| pane.pane)
        .expect("left pane");

    client.send(&Request::Action {
        action: ClientAction::ResizeSplit {
            dir: muster_core::FocusDir::Left,
            delta_percent: 20,
        },
    });
    let resized = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.panes.len() == 2 && rect_for(layout, left_pane).width == 30
    });
    assert_eq!(
        rect_for(&resized, left_pane),
        muster_core::Rect::new(0, 0, 30, 29)
    );

    client.send(&Request::Action {
        action: ClientAction::ResizeSplit {
            dir: muster_core::FocusDir::Right,
            delta_percent: 100,
        },
    });
    let clamped = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.panes.len() == 2 && rect_for(layout, left_pane).width == 90
    });
    assert_eq!(rect_for(&clamped, left_pane).width, 90);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn server_exits_when_last_pane_exits() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("pane-exit");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let attach = client.attach(80, 24);
    let pane = match attach {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };
    client.send(&Request::Input {
        pane,
        bytes_b64: encode_bytes(b"exit\r"),
    });

    env.wait_for_server_exit(Duration::from_secs(5));
    assert!(
        !env.socket.exists(),
        "socket should be removed: {}",
        env.socket.display()
    );
}

#[test]
fn pane_ids_remain_unique_across_tabs_and_splits() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("unique");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let attach = client.attach(100, 30);
    let first_pane = match attach {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    client.send(&Request::Action {
        action: ClientAction::NewTab,
    });
    let tab2 = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 2 && layout.active == 1
    });
    let second_tab_pane = tab2.focused;
    assert_ne!(first_pane, second_tab_pane);

    client.send(&Request::Action {
        action: ClientAction::PrevTab,
    });
    client.read_layout_until(Duration::from_secs(5), |layout| layout.active == 0);
    client.send(&Request::Action {
        action: ClientAction::SplitH,
    });
    let split = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 0 && layout.panes.len() == 2
    });
    assert!(split.panes.iter().any(|pane| pane.pane == first_pane));
    assert!(split.panes.iter().all(|pane| pane.pane != second_tab_pane));

    client.send(&Request::Action {
        action: ClientAction::NextTab,
    });
    let tab2_again = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 1 && layout.panes.len() == 1
    });
    assert_eq!(tab2_again.focused, second_tab_pane);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn unknown_pane_input_does_not_kill_server() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("bad-pane");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    client.attach(80, 24);
    client.send(&Request::Input {
        pane: muster_core::PaneId::new(999),
        bytes_b64: encode_bytes(b"x"),
    });
    client.send(&Request::Action {
        action: ClientAction::NewTab,
    });
    let layout = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 2 && layout.active == 1
    });
    assert_eq!(layout.tabs.len(), 2);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn second_client_attach_disconnects_first_client() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("two-client");
    env.spawn_server();
    env.wait_for_socket();

    let mut first = RawClient::connect(&env.socket);
    first.attach(80, 24);
    let mut second = RawClient::connect(&env.socket);
    second.attach(80, 24);

    // 2つ目の attach より前に送信済みの Output 等が先に届くのは正当なので、
    // 切断通知(または切断)が観測されるまで読み飛ばす。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match first.read_message_result(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMsg::ClientDetached { reason }) => {
                assert!(reason.contains("another client"));
                break;
            }
            Err(error) if error.contains("disconnected") => break,
            Ok(ServerMsg::Output { .. })
            | Ok(ServerMsg::LayoutChanged { .. })
            | Ok(ServerMsg::PaneExited { .. }) => {
                assert!(
                    Instant::now() < deadline,
                    "first client was never detached (kept receiving messages)"
                );
            }
            other => panic!("expected first client to be detached, got {other:?}"),
        }
    }

    second.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn exiting_front_tab_keeps_active_tab_on_same_logical_tab() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("active");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let attach = client.attach(80, 24);
    let first_pane = match attach {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };
    client.send(&Request::Action {
        action: ClientAction::NewTab,
    });
    let tab2 = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 2 && layout.active == 1
    });
    let second_pane = tab2.focused;

    client.send(&Request::Input {
        pane: first_pane,
        bytes_b64: encode_bytes(b"exit\r"),
    });
    let layout = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 1 && layout.active == 0
    });
    assert_eq!(layout.focused, second_pane);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn attached_report_done_emits_notify_message() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("notify");
    let config = env.write_config(
        r#"
        [notifications]
        min_working_secs = 0
        focused_pane = true
        backend = "osc"
        "#,
    );
    env.spawn_server_with_config(&config);
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let pane = match client.attach(80, 24) {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };
    client.send(&Request::AgentReport {
        pane,
        state: muster_core::AgentState::Working,
        agent: Some("claude".to_string()),
    });
    client.send(&Request::AgentReport {
        pane,
        state: muster_core::AgentState::Done,
        agent: Some("claude".to_string()),
    });

    let start = Instant::now();
    let mut saw_notify = false;
    while start.elapsed() < Duration::from_secs(5) {
        if let ServerMsg::Notify {
            pane: got_pane,
            state,
            agent,
            body,
            backend,
            ..
        } = client.read_message(Duration::from_secs(1))
        {
            assert_eq!(got_pane, pane);
            assert_eq!(state, muster_core::AgentState::Done);
            assert_eq!(agent, "claude");
            assert!(body.contains("claude @ pane 1 — done"));
            assert_eq!(backend, muster_proto::NotifyBackend::Osc);
            saw_notify = true;
            break;
        }
    }
    assert!(saw_notify, "did not receive ServerMsg::Notify");

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn detached_report_runs_notification_hook_without_notify_message() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("hook");
    let hook_file = env.dir.join("hook.txt");
    let config = env.write_config(&format!(
        r#"
        [notifications]
        min_working_secs = 0
        backend = "none"

        [notifications.hooks]
        command = "printf '%s:%s:%s' '{{pane}}' '{{state}}' '{{agent}}' > {}"
        "#,
        hook_file.display()
    ));
    env.spawn_server_with_config(&config);
    env.wait_for_socket();

    let mut reporter = RawClient::connect(&env.socket);
    reporter.send(&Request::AgentReport {
        pane: muster_core::PaneId::new(1),
        state: muster_core::AgentState::Working,
        agent: Some("claude".to_string()),
    });
    reporter.send(&Request::AgentReport {
        pane: muster_core::PaneId::new(1),
        state: muster_core::AgentState::Done,
        agent: Some("claude".to_string()),
    });

    let start = Instant::now();
    let mut saw_hook = false;
    while start.elapsed() < Duration::from_secs(5) {
        if let Ok(contents) = fs::read_to_string(&hook_file) {
            assert_eq!(contents, "1:done:claude");
            saw_hook = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_hook, "hook did not write {}", hook_file.display());

    let mut client = RawClient::connect(&env.socket);
    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

struct TestEnv {
    dir: PathBuf,
    socket: PathBuf,
    session: String,
    child: Mutex<Option<Child>>,
}

impl TestEnv {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir =
            PathBuf::from("/tmp").join(format!("mst-{prefix}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp socket dir");
        let session = format!("{prefix}-{nonce}");
        let socket = dir.join(format!("{session}.sock"));
        Self {
            dir,
            socket,
            session,
            child: Mutex::new(None),
        }
    }

    fn spawn_server(&self) {
        self.spawn_server_inner(None);
    }

    fn spawn_server_with_config(&self, config: &Path) {
        self.spawn_server_inner(Some(config));
    }

    fn spawn_server_inner(&self, config: Option<&Path>) {
        let mut command = Command::new(muster());
        command
            .args(["server", "--session", &self.session])
            .env("MUSTER_SOCK_DIR", &self.dir)
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(config) = config {
            command.env("MUSTER_CONFIG", config);
        }
        let child = command.spawn().expect("spawn muster server");
        *self.child.lock().expect("child lock") = Some(child);
    }

    fn write_config(&self, contents: &str) -> PathBuf {
        let path = self.dir.join("config.toml");
        fs::write(&path, contents).expect("write config");
        path
    }

    fn wait_for_socket(&self) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if self.socket.exists() && UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("socket did not become ready: {}", self.socket.display());
    }

    fn wait_for_server_exit(&self, timeout: Duration) {
        let mut guard = self.child.lock().expect("child lock");
        let child = guard.as_mut().expect("server child");
        wait_for_exit(child, timeout);
        *guard = None;
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.lock().expect("child lock").take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct RawClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl RawClient {
    fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).expect("connect socket");
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set read timeout");
        let writer = stream.try_clone().expect("clone socket writer");
        Self {
            reader: BufReader::new(stream),
            writer,
        }
    }

    fn attach(&mut self, cols: u16, rows: u16) -> ServerMsg {
        self.send(&Request::Attach { cols, rows });
        loop {
            let message = self.read_message(Duration::from_secs(5));
            if matches!(message, ServerMsg::AttachOk { .. }) {
                return message;
            }
        }
    }

    fn send(&mut self, request: &Request) {
        let line = to_line(request).expect("serialize request");
        self.writer
            .write_all(line.as_bytes())
            .expect("write request");
        self.writer.flush().expect("flush request");
    }

    fn read_output_containing(&mut self, needle: &str, timeout: Duration) -> String {
        let start = Instant::now();
        let mut output = String::new();
        while start.elapsed() < timeout {
            if let ServerMsg::Output { bytes_b64, .. } = self.read_message(Duration::from_secs(1)) {
                let bytes = decode_bytes(&bytes_b64).expect("decode output");
                output.push_str(&String::from_utf8_lossy(&bytes));
                if output.contains(needle) {
                    return output;
                }
            }
        }
        panic!("timed out waiting for output containing {needle:?}; got {output:?}");
    }

    fn read_layout_until(
        &mut self,
        timeout: Duration,
        mut predicate: impl FnMut(&muster_proto::LayoutView) -> bool,
    ) -> muster_proto::LayoutView {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let ServerMsg::LayoutChanged { layout, .. } =
                self.read_message(Duration::from_secs(1))
                && predicate(&layout)
            {
                return layout;
            }
        }
        panic!("timed out waiting for expected layout");
    }

    fn read_message(&mut self, timeout: Duration) -> ServerMsg {
        self.read_message_result(timeout)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn read_message_result(&mut self, timeout: Duration) -> std::result::Result<ServerMsg, String> {
        let start = Instant::now();
        let mut line = String::new();
        while start.elapsed() < timeout {
            match self.reader.read_line(&mut line) {
                Ok(0) => return Err("server disconnected".to_string()),
                Ok(_) => {
                    let message = server_msg_from_line(&line)
                        .map_err(|error| format!("parse server message: {error}"))?;
                    line.clear();
                    return Ok(message);
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => return Err(format!("read server message: {error}")),
            }
        }
        Err("timed out waiting for server message".to_string())
    }
}

fn rect_for(layout: &muster_proto::LayoutView, pane: muster_core::PaneId) -> muster_core::Rect {
    layout
        .panes
        .iter()
        .find(|pane_rect| pane_rect.pane == pane)
        .map(|pane_rect| pane_rect.rect)
        .expect("pane rect")
}

fn snapshot_text(snapshot: &GridSnapshot) -> String {
    let mut text = String::new();
    for row in 0..snapshot.rows {
        for col in 0..snapshot.cols {
            let cell =
                &snapshot.cells[usize::from(row) * usize::from(snapshot.cols) + usize::from(col)];
            if !cell.wide_spacer {
                text.push_str(&cell.text);
            }
        }
        text.push('\n');
    }
    text
}

fn wait_for_exit(child: &mut Child, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(status) = child.try_wait().expect("poll server") {
            assert!(status.success(), "server exited with {status}");
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    panic!("server did not exit");
}

fn unix_sockets_supported() -> bool {
    for _ in 0..16 {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let counter = SOCKET_PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from("/tmp").join(format!(
            "mst-probe-{}-{counter}-{nonce}.sock",
            std::process::id()
        ));
        match UnixListener::bind(&path) {
            Ok(listener) => {
                drop(listener);
                let _ = fs::remove_file(path);
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return false,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("unexpected AF_UNIX probe failure: {error}"),
        }
    }
    panic!("could not allocate unique AF_UNIX probe path");
}
