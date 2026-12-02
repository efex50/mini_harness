use harness_core::tools::{
    ToolOutputLimits, WorkspaceGuard, read::ReadArgs, read::run_read, search::SearchArgs,
    search::run_search, set_tool_output_limits, shell::ShellArgs, shell::run_shell,
    tool_output_limits,
};

#[tokio::test]
async fn custom_tool_output_limits_apply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let read_file = root.join("read.txt");
    let mut read_contents = String::new();
    for i in 1..=200 {
        read_contents.push_str(&format!("line {i:03}\n"));
    }
    std::fs::write(&read_file, read_contents).unwrap();

    let search_file = root.join("search.txt");
    let mut search_contents = String::new();
    for i in 1..=200 {
        search_contents.push_str(&format!("needle {i:03} {}\n", "x".repeat(80)));
    }
    std::fs::write(&search_file, search_contents).unwrap();

    let guard = WorkspaceGuard::new(root.to_path_buf(), true).unwrap();
    let defaults = tool_output_limits();
    assert_eq!(
        defaults,
        ToolOutputLimits {
            read_max_bytes: 65_536,
            shell_max_bytes: 20_480,
            search_max_line_chars: 200,
            search_max_bytes: 65_536,
        }
    );

    set_tool_output_limits(ToolOutputLimits {
        read_max_bytes: 128,
        shell_max_bytes: 1_024,
        search_max_line_chars: 16,
        search_max_bytes: 256,
    });
    assert_eq!(tool_output_limits().read_max_bytes, 128);

    let read_out = run_read(
        &guard,
        ReadArgs {
            path: "read.txt".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        read_out.contains("byte output cap reached"),
        "read output was not capped: {read_out}"
    );

    let search_out = run_search(
        &guard,
        SearchArgs {
            query: Some("needle".into()),
            glob: Some("search.txt".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        search_out.contains("... (+"),
        "search lines were not truncated: {search_out}"
    );
    assert!(
        search_out.contains("output truncated at 256 bytes"),
        "search output was not capped: {search_out}"
    );

    let shell_out = run_shell(
        &guard,
        ShellArgs {
            command: "seq 1 5000".into(),
            timeout_ms: Some(5_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        shell_out.contains("max_output=1024B"),
        "shell output was not capped: {shell_out}"
    );

    set_tool_output_limits(defaults);
    assert_eq!(tool_output_limits(), defaults);
}
