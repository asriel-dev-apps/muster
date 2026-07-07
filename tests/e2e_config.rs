use std::fs;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

static PROBE_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn muster() -> &'static str {
    env!("CARGO_BIN_EXE_muster")
}

#[test]
fn config_prefix_ctrl_a_detaches() {
    if !unix_sockets_supported() {
        eprintln!("skipping: AF_UNIX sockets are not permitted in this sandbox");
        return;
    }

    let env = TestEnv::new("config-prefix");
    fs::write(
        &env.config,
        r#"
        [keys]
        prefix = "ctrl+a"

        [keys.normal]
        "prefix d" = "detach"
        "#,
    )
    .expect("write config");

    let mut server = env.spawn_server();
    env.wait_for_socket();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let mut cmd = CommandBuilder::new(muster());
    cmd.args(["attach", "--session", &env.session]);
    cmd.env("MUSTER_SOCK_DIR", env.dir.to_string_lossy().as_ref());
    cmd.env("MUSTER_CONFIG", env.config.to_string_lossy().as_ref());
    cmd.env("SHELL", "/bin/sh");
    let mut child = pair.slave.spawn_command(cmd).expect("spawn attach");
    let mut writer = pair.master.take_writer().expect("pty writer");

    // 起動直後(attach 完了前)のキーは破棄され得るため、固定 sleep ではなく
    // クライアントがステータスバーを描画するまで待ってから prefix を送る。
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let ready = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match std::io::Read::read(&mut reader, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    seen.extend_from_slice(&buf[..n]);
                    if String::from_utf8_lossy(&seen).contains("NORMAL") {
                        let _ = ready.0.send(());
                        // 以後も読み続けて PTY バッファ詰まりを防ぐ
                        seen.clear();
                    }
                }
            }
        }
    });
    ready
        .1
        .recv_timeout(Duration::from_secs(5))
        .expect("client did not render status bar in time");
    std::thread::sleep(Duration::from_millis(200));
    writer.write_all(b"\x01").expect("send ctrl-a");
    writer.flush().expect("flush prefix");
    std::thread::sleep(Duration::from_millis(100));
    writer.write_all(b"d").expect("send d");
    writer.flush().expect("flush keys");

    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("poll attach") {
            assert!(status.success(), "attach exited with {status:?}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "attach did not detach after configured prefix"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let kill = Command::new(muster())
        .args(["kill-server", "--session", &env.session])
        .env("MUSTER_SOCK_DIR", &env.dir)
        .env("SHELL", "/bin/sh")
        .status()
        .expect("kill server");
    assert!(kill.success(), "kill-server failed: {kill:?}");
    wait_for_child_exit(&mut server, Duration::from_secs(5));
}

struct TestEnv {
    session: String,
    dir: PathBuf,
    socket: PathBuf,
    config: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        // macOS の sun_path は 104 バイト制限のため、temp_dir()(長い /var/folders/...)
        // ではなく短い /tmp 直下 + 短いセッション名を使う。
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos()
            % 1_000_000_000;
        let counter = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session = format!("e2e-{name}-{}-{counter}-{nonce}", std::process::id());
        let dir = PathBuf::from("/tmp").join(format!("mst-{session}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let socket = dir.join(format!("{session}.sock"));
        let config = dir.join("config.toml");
        Self {
            session,
            dir,
            socket,
            config,
        }
    }

    fn spawn_server(&self) -> Child {
        Command::new(muster())
            .args(["server", "--session", &self.session])
            .env("MUSTER_SOCK_DIR", &self.dir)
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn server")
    }

    fn wait_for_socket(&self) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("server did not create socket {}", self.socket.display());
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if child.try_wait().expect("poll child").is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    panic!("child did not exit");
}

fn unix_sockets_supported() -> bool {
    let path = std::env::temp_dir().join(format!(
        "muster-e2e-probe-{}-{}.sock",
        std::process::id(),
        PROBE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    match UnixListener::bind(&path) {
        Ok(listener) => {
            drop(listener);
            let _ = fs::remove_file(&path);
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => false,
        Err(error) => panic!("unexpected AF_UNIX probe failure: {error}"),
    }
}
