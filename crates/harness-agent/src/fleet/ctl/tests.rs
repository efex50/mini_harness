use super::*;

#[test]
fn parse_octal_mode_accepts_common_forms_and_rejects_invalid() {
    assert_eq!(parse_octal_mode("0644").unwrap(), 0o644);
    assert_eq!(parse_octal_mode("644").unwrap(), 0o644);
    assert_eq!(parse_octal_mode("0o600").unwrap(), 0o600);
    assert_eq!(parse_octal_mode("07777").unwrap(), 0o7777);
    assert!(parse_octal_mode("").is_err());
    assert!(parse_octal_mode("0899").is_err());
    assert!(parse_octal_mode("10000").is_err());
    assert!(parse_octal_mode("rw-r--r--").is_err());
}

#[test]
fn target_exists_has_dedicated_error_code_exit() {
    assert_eq!(ERR_TARGET_EXISTS, -32009);
    let err = anyhow::anyhow!("RPC error -32009: target exists");
    assert_eq!(extract_rpc_error_code(&err), Some(ERR_TARGET_EXISTS));
    assert_eq!(map_rpc_error_to_exit(&err), EXIT_FAILED);
}

#[test]
fn parse_worker_path_splits_on_first_colon() {
    assert_eq!(
        parse_worker_path("w1:/a/b:c").unwrap(),
        ("w1".to_string(), "/a/b:c".to_string())
    );
    assert_eq!(
        parse_worker_path("w1:").unwrap(),
        ("w1".to_string(), String::new())
    );
    assert!(parse_worker_path("nocolon").is_err());
    assert!(parse_worker_path(":x").is_err());
}

#[test]
fn sanitize_terminal_strips_ansi_and_control_chars_g12() {
    // CSI sequences are removed entirely.
    assert_eq!(sanitize_terminal("\x1b[2J\x1b[1;31mhost\x1b[0m"), "host");
    // Two-character escapes are removed.
    assert_eq!(sanitize_terminal("\x1bcx"), "x");
    // OSC-style and other control characters become spaces.
    assert_eq!(sanitize_terminal("a\u{7}b\rc"), "a b c");
    // OSC payloads are skipped through their terminator (BEL or ST), not left behind
    // as literal text (neon review).
    assert_eq!(sanitize_terminal("\x1b]0;pwned\x07host"), "host");
    assert_eq!(sanitize_terminal("\x1b]8;;http://x\x1b\\host"), "host");
    // Unterminated OSC still cannot inject: payload is dropped.
    assert_eq!(sanitize_terminal("\x1b]0;pwned"), "");
    // Regular text is untouched.
    assert_eq!(
        sanitize_terminal("build-01/linux x86_64"),
        "build-01/linux x86_64"
    );

    // A hostile worker table cell cannot inject escapes into the terminal.
    let w = WorkerView {
        id: "w1".into(),
        hostname: String::new(),
        os: "\x1b[31m".into(),
        arch: "x86".into(),
        version: String::new(),
        cwd: "/w".into(),
        tags: vec!["\x1b]0;pwned\x07".into()],
        permission: "auto-read".into(),
        allow_outside_workspace: false,
        prompt: false,
        peer: String::new(),
        connected_secs: 0,
        rtt_ms: None,
        status: "online".into(),
        active_tasks: 0,
        inflight: 0,
        draining: false,
        token_id: None,
        token_name: None,
        health: None,
    };
    let lines = format_worker_table(&[w]);
    let joined = lines.join("\n");
    assert!(!joined.contains('\x1b'), "escape byte leaked: {joined:?}");
    assert!(!joined.contains('\u{7}'), "BEL leaked: {joined:?}");
}

#[test]
fn parse_duration_arg_variants() {
    assert_eq!(parse_duration_arg("30s").unwrap(), Duration::from_secs(30));
    assert_eq!(parse_duration_arg("5m").unwrap(), Duration::from_secs(300));
    assert_eq!(
        parse_duration_arg("500ms").unwrap(),
        Duration::from_millis(500)
    );
    assert_eq!(parse_duration_arg("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(parse_duration_arg("30").unwrap(), Duration::from_secs(30));
    assert_eq!(
        parse_duration_arg("  15s  ").unwrap(),
        Duration::from_secs(15)
    );

    assert!(parse_duration_arg("").is_err());
    assert!(parse_duration_arg("   ").is_err());
    assert!(parse_duration_arg("-5s").is_err());
    assert!(parse_duration_arg("10x").is_err());
    assert!(parse_duration_arg("abc").is_err());
}

#[test]
fn exit_code_severity_ordering() {
    let ordered = [
        EXIT_CTL_ERR,     // 2
        EXIT_INTERRUPTED, // 130
        EXIT_NO_TARGETS,  // 3
        EXIT_TIMEOUT,     // 124
        EXIT_FAILED,      // 1
        EXIT_OK,          // 0
    ];

    for (i, &high) in ordered.iter().enumerate() {
        for &low in &ordered[i..] {
            assert_eq!(combine_exit_codes(high, low), high);
            assert_eq!(combine_exit_codes(low, high), high);
        }
    }
}

#[test]
fn normalize_fleet_server_addr_variants() {
    assert_eq!(normalize_fleet_server_addr(""), "127.0.0.1:7878");
    assert_eq!(normalize_fleet_server_addr("   "), "127.0.0.1:7878");
    assert_eq!(normalize_fleet_server_addr("localhost"), "localhost:7878");
    assert_eq!(
        normalize_fleet_server_addr("10.0.0.5:9000"),
        "10.0.0.5:9000"
    );
    assert_eq!(normalize_fleet_server_addr("[::1]"), "[::1]:7878");
    assert_eq!(normalize_fleet_server_addr("[::1]:9443"), "[::1]:9443");
    assert_eq!(normalize_fleet_server_addr("::1"), "[::1]:7878");
}

#[test]
fn format_fanout_block_and_counts() {
    let ok_params = json!({
        "worker": "w1",
        "status": "ok",
        "exitCode": 0,
        "duration_ms": 15,
        "output": "hello"
    });
    let block = format_fanout_block(&ok_params);
    assert_eq!(block, "── w1 ✓ exit 0 · 15ms ──\nhello\n");

    let mut stats = FanoutStats::default();
    stats.record_result(&ok_params);
    let counts = stats.resolve_counts(&json!({}));
    assert!(!counts.any_failed());
    assert_eq!(
        counts.summary_line(),
        "1/1 ok · 0 failed · 0 timeout · 0 offline"
    );
}

#[test]
fn worker_table_renders_health_column_when_present() {
    let base = WorkerView {
        id: "w1".to_string(),
        hostname: "h1".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        version: "0.1.0".to_string(),
        cwd: "/repo".to_string(),
        tags: vec![],
        permission: "auto-read".to_string(),
        allow_outside_workspace: false,
        prompt: true,
        peer: "127.0.0.1:4000".to_string(),
        connected_secs: 60,
        rtt_ms: Some(2),
        status: "online".to_string(),
        active_tasks: 0,
        inflight: 0,
        draining: false,
        token_id: None,
        token_name: None,
        health: None,
    };

    let no_health = format_worker_table(std::slice::from_ref(&base));
    assert!(!no_health[0].contains("LOAD/MEM/DISK"));

    let mut with_health = base;
    with_health.health = Some(WorkerHealth {
        load: Some([0.52, 0.40, 0.30]),
        cpus: Some(4),
        mem_total_bytes: Some(100 << 30),
        mem_available_bytes: Some(57 << 30),
        disk_free_bytes: Some(120 << 30),
        disk_total_bytes: Some(500 << 30),
        ..Default::default()
    });
    let lines = format_worker_table(&[with_health]);
    assert!(lines[0].contains("LOAD/MEM/DISK"), "{}", lines[0]);
    assert!(lines[1].contains("0.52 | 43% | 120G"), "{}", lines[1]);
}
