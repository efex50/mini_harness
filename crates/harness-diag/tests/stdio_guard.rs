//! Runs without the libtest harness: it rewires this process's own stdout and stderr.

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use harness_diag::{DiagConfig, LogQuery, init, stdio_guard};

    let diag = init(DiagConfig::default()).unwrap();
    assert!(
        init(DiagConfig::default()).is_err(),
        "second init must fail"
    );

    let dir = tempfile::tempdir().unwrap();
    let crash_log = dir.path().join("stderr.log");

    // Kept so that stderr can be restored before asserting; failures stay visible.
    // SAFETY: dup only creates a new descriptor.
    let saved_stderr = unsafe { libc::dup(libc::STDERR_FILENO) };
    assert!(saved_stderr >= 0);

    let mut real_stdout = stdio_guard::take_stdout().unwrap();
    stdio_guard::redirect_stdout_to_logger().unwrap();
    stdio_guard::redirect_stderr_to_logger(Some(crash_log.clone())).unwrap();

    println!("stray out password=hunter2");
    eprintln!("stray err token=abc123");
    eprintln!("-----BEGIN PRIVATE KEY-----\nMIIkeybody\n-----END PRIVATE KEY-----");
    let child = std::process::Command::new("sh")
        .args(["-c", "echo from-child"])
        .status();

    let find = |target: &str| {
        diag.store
            .query(&LogQuery {
                targets: vec![target.to_string()],
                ..Default::default()
            })
            .iter()
            .map(|r| r.message.clone())
            .collect::<Vec<_>>()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while (find("mh::stray_stdout").len() < 2 || find("mh::stderr").len() < 2)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }

    // SAFETY: `saved_stderr` is the valid descriptor duplicated above.
    assert!(unsafe { libc::dup2(saved_stderr, libc::STDERR_FILENO) } >= 0);

    assert!(child.unwrap().success());
    assert_eq!(
        find("mh::stray_stdout"),
        ["stray out password=[REDACTED]", "from-child"]
    );
    assert_eq!(
        find("mh::stderr"),
        ["stray err token=[REDACTED]", "[REDACTED]"]
    );

    let crash = std::fs::read_to_string(&crash_log).unwrap();
    assert_eq!(crash, "stray err token=[REDACTED]\n[REDACTED]\n");
    let mode = std::fs::metadata(&crash_log).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    writeln!(real_stdout, "stdio_guard: ok").unwrap();
}
