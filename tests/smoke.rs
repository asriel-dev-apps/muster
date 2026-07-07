use std::process::Command;

fn muster() -> &'static str {
    env!("CARGO_BIN_EXE_muster")
}

#[test]
fn headless_smoke_prints_lines() {
    let output = Command::new(muster())
        .args(["--headless-smoke", "printf \"hello\\nworld\\n\""])
        .output()
        .expect("run muster headless smoke");
    assert!(
        output.status.success(),
        "status: {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("hello"), "{stdout}");
    assert!(stdout.contains("world"), "{stdout}");
}

#[test]
fn headless_smoke_prints_cjk() {
    let output = Command::new(muster())
        .args(["--headless-smoke", "echo あいう漢字"])
        .output()
        .expect("run muster headless cjk smoke");
    assert!(
        output.status.success(),
        "status: {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("あいう漢字"), "{stdout}");
}

#[test]
fn headless_smoke_strips_color() {
    let output = Command::new(muster())
        .args(["--headless-smoke", "printf \"\\x1b[31mred\\x1b[0m\""])
        .output()
        .expect("run muster headless sgr smoke");
    assert!(
        output.status.success(),
        "status: {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("red"), "{stdout}");
}
