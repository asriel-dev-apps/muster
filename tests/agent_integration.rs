//! M3 integration coverage: pane env injection, `muster report` ->
//! AgentStateChanged, and jump_next_done/jump_back navigation across tabs.
//!
//! Follows the same test-harness conventions as tests/server_client.rs:
//! socket dir under `/tmp` with a short name (macOS `sun_path` is capped at
//! 104 bytes), `SHELL=/bin/sh` fixed (an interactive login shell can prompt
//! for an ssh-agent passphrase and eat test input), readiness polling
//! instead of fixed sleeps, and read loops that tolerate in-flight
//! `Output`/`LayoutChanged` messages arriving before the message under test.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use muster_core::{AgentState, PaneId};
use muster_proto::{
    ClientAction, LayoutView, Request, ServerMsg, encode_bytes, server_msg_from_line, to_line,
};

static PROBE_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn muster() -> &'static str {
    env!("CARGO_BIN_EXE_muster")
}

#[test]
fn pane_env_injection_exposes_muster_variables() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("envinj");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let pane = match client.attach(80, 24) {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    client.send(&Request::Input {
        pane,
        bytes_b64: encode_bytes(
            b"printf 'pane=%s session=%s sock=%s flag=%s\\n' \"$MUSTER_PANE_ID\" \"$MUSTER_SESSION\" \"$MUSTER_SOCK\" \"$MUSTER\"\r",
        ),
    });

    // The substituted values (not the literal `$MUSTER_...` echoed input)
    // are what we search for, so this can't false-positive on PTY echo of
    // the command itself.
    let needle = format!("pane={}", pane.get());
    let output = client.read_output_containing(&needle, Duration::from_secs(5));
    assert!(
        output.contains(&format!("session={}", env.session)),
        "{output:?}"
    );
    assert!(
        output.contains(&format!("sock={}", env.socket.display())),
        "{output:?}"
    );
    assert!(output.contains("flag=1"), "{output:?}");

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn muster_report_subprocess_emits_agent_state_changed() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("report");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let pane = match client.attach(80, 24) {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    let status = Command::new(muster())
        .args([
            "report",
            "--state",
            "done",
            "--pane",
            &pane.get().to_string(),
            "--sock",
            &env.socket.to_string_lossy(),
            "--agent",
            "claude",
        ])
        .env("SHELL", "/bin/sh")
        .status()
        .expect("spawn muster report");
    assert!(status.success(), "muster report exited with {status:?}");

    let (state, kind) = client.read_agent_state_changed(pane, Duration::from_secs(5));
    assert_eq!(state, AgentState::Done);
    assert_eq!(kind, muster_core::AgentKind::Claude);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn muster_report_resolves_pane_and_sock_from_env_inside_a_pane() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("report-env");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let pane = match client.attach(80, 24) {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    // No --pane/--sock: this pane's shell already has MUSTER_PANE_ID /
    // MUSTER_SOCK / MUSTER_SESSION injected by the server, so `muster
    // report` run from inside it must resolve them from the environment.
    let command = format!("{} report --state working\r", muster());
    client.send(&Request::Input {
        pane,
        bytes_b64: encode_bytes(command.as_bytes()),
    });

    let (state, _kind) = client.read_agent_state_changed(pane, Duration::from_secs(5));
    assert_eq!(state, AgentState::Working);

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn jump_next_blocked_focuses_oldest_blocked_pane_across_tabs() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("jump-blocked");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let tab1_pane = match client.attach(100, 30) {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    client.send(&Request::Action {
        action: ClientAction::NewTab,
    });
    let tab2 = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 2 && layout.active == 1
    });
    let tab2_pane = tab2.focused;

    client.send(&Request::Action {
        action: ClientAction::PrevTab,
    });
    client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 0 && layout.focused == tab1_pane
    });

    client.send(&Request::AgentReport {
        pane: tab2_pane,
        state: AgentState::Blocked,
        agent: Some("claude".to_string()),
    });
    client.read_agent_state_changed(tab2_pane, Duration::from_secs(5));

    client.send(&Request::Action {
        action: ClientAction::JumpNextBlocked,
    });
    let jumped = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 1 && layout.focused == tab2_pane
    });
    assert_eq!(
        jumped.unread_blocked, 0,
        "focusing the blocked pane dequeues it"
    );

    client.send(&Request::Action {
        action: ClientAction::KillServer,
    });
    env.wait_for_server_exit(Duration::from_secs(5));
}

#[test]
fn jump_next_done_focuses_oldest_done_pane_then_dequeues_and_jump_back_restores() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }
    let env = TestEnv::new("jump");
    env.spawn_server();
    env.wait_for_socket();

    let mut client = RawClient::connect(&env.socket);
    let tab1_pane = match client.attach(100, 30) {
        ServerMsg::AttachOk { layout, .. } => layout.focused,
        other => panic!("expected attach ok, got {other:?}"),
    };

    client.send(&Request::Action {
        action: ClientAction::NewTab,
    });
    let tab2 = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.tabs.len() == 2 && layout.active == 1
    });
    let tab2_pane = tab2.focused;
    assert_ne!(tab1_pane, tab2_pane);

    client.send(&Request::Action {
        action: ClientAction::PrevTab,
    });
    client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 0 && layout.focused == tab1_pane
    });

    client.send(&Request::AgentReport {
        pane: tab2_pane,
        state: AgentState::Done,
        agent: Some("claude".to_string()),
    });
    client.read_agent_state_changed(tab2_pane, Duration::from_secs(5));

    client.send(&Request::Action {
        action: ClientAction::JumpNextDone,
    });
    let jumped = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 1 && layout.focused == tab2_pane
    });
    assert_eq!(jumped.unread_done, 0, "focusing the done pane dequeues it");

    // Second JumpNextDone is a no-op: the queue is already empty, so focus
    // (and everything else in the layout) should be unchanged.
    client.send(&Request::Action {
        action: ClientAction::JumpNextDone,
    });
    let after_second_jump = client.read_next_layout(Duration::from_secs(5));
    assert_eq!(after_second_jump.active, jumped.active);
    assert_eq!(after_second_jump.focused, jumped.focused);
    assert_eq!(after_second_jump.unread_done, 0);

    client.send(&Request::Action {
        action: ClientAction::JumpBack,
    });
    let back = client.read_layout_until(Duration::from_secs(5), |layout| {
        layout.active == 0 && layout.focused == tab1_pane
    });
    assert_eq!(back.active, 0);
    assert_eq!(back.focused, tab1_pane);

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
            PathBuf::from("/tmp").join(format!("mst-a-{prefix}-{}-{nonce}", std::process::id()));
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
        let child = Command::new(muster())
            .args(["server", "--session", &self.session])
            .env("MUSTER_SOCK_DIR", &self.dir)
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn muster server");
        *self.child.lock().expect("child lock") = Some(child);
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
                let bytes = muster_proto::decode_bytes(&bytes_b64).expect("decode output");
                output.push_str(&String::from_utf8_lossy(&bytes));
                if output.contains(needle) {
                    return output;
                }
            }
        }
        panic!("timed out waiting for output containing {needle:?}; got {output:?}");
    }

    /// Reads messages (tolerating in-flight `Output`/`LayoutChanged`
    /// traffic) until an `AgentStateChanged` for `pane` arrives.
    fn read_agent_state_changed(
        &mut self,
        pane: PaneId,
        timeout: Duration,
    ) -> (AgentState, muster_core::AgentKind) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let ServerMsg::AgentStateChanged {
                pane: event_pane,
                state,
                kind,
            } = self.read_message(Duration::from_secs(1))
                && event_pane == pane
            {
                return (state, kind);
            }
        }
        panic!("timed out waiting for AgentStateChanged for {pane:?}");
    }

    fn read_layout_until(
        &mut self,
        timeout: Duration,
        mut predicate: impl FnMut(&LayoutView) -> bool,
    ) -> LayoutView {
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

    /// Reads the next `LayoutChanged` message, whatever it says (used to
    /// assert a "no-op" action still yields a layout equal to before).
    fn read_next_layout(&mut self, timeout: Duration) -> LayoutView {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let ServerMsg::LayoutChanged { layout, .. } =
                self.read_message(Duration::from_secs(1))
            {
                return layout;
            }
        }
        panic!("timed out waiting for a layout update");
    }

    fn read_message(&mut self, timeout: Duration) -> ServerMsg {
        self.read_message_result(timeout)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    fn read_message_result(&mut self, timeout: Duration) -> Result<ServerMsg, String> {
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
        let counter = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from("/tmp").join(format!(
            "mst-a-probe-{}-{counter}-{nonce}.sock",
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
