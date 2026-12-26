use code_context::shared_mcp::dispatch;
use serde_json::json;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct PrivateDaemon(Child);
impl Drop for PrivateDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn shared_mcp_routes_host_dispatch_delays_without_relaxing_policy_or_repeating_work() {
    let initialized = dispatch(json!({"jsonrpc":"2.0","id":1,"method":"initialize"})).unwrap();
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    for expected in [
        "prefer these backend MCP tools",
        "Do not duplicate pending lookups",
        "cctx --backend shared",
        "Never switch transport to bypass",
    ] {
        assert!(instructions.contains(expected), "{expected}");
    }
    let listed = dispatch(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 7);
    for name in ["code_files", "code_grep", "code_context", "code_read"] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains("backend MCP tools avoid native extension-host dispatch"));
        assert!(description.contains("Do not duplicate a pending native call"));
        if matches!(name, "code_grep" | "code_context") {
            assert!(description.contains("Set regex=true"));
            assert!(tool["inputSchema"]["properties"]["pattern"]["description"]
                .as_str().unwrap().contains("not semantic or keyword search"));
            assert_eq!(tool["inputSchema"]["properties"]["regex"]["default"], false);
        }
    }
}

#[test]
fn shared_mcp_rejects_invalid_request_shapes_and_identifiers() {
    for input in [
        json!([]),
        json!({"jsonrpc":"2.0","method":3}),
        json!({"jsonrpc":"2.0","method":"ping","id":{}}),
    ] {
        assert_eq!(dispatch(input).unwrap()["error"]["code"], -32600);
    }
    assert!(dispatch(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
    let value = dispatch(json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"code_grep","arguments":{"root":"relative","pattern":"x"}}}))
    .unwrap();
    assert_eq!(value["result"]["isError"], true);
}

#[test]
fn shared_stdio_enforces_frame_budget_and_json_only_output() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("state");
    let log = directory.path().join("daemon.log");
    let binary = env!("CARGO_BIN_EXE_cctx");
    let mut daemon = PrivateDaemon(Command::new(binary).env("CCTX_HOME", &home)
        .env_remove("CCTX_IO_GUARD").env_remove("CCTX_MEMORY_GUARD")
        .arg("daemon").stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap()).spawn().unwrap());
    let started = Instant::now();
    loop {
        let ping = Command::new(binary).env("CCTX_HOME", &home).arg("ping").output().unwrap();
        if ping.status.success() { break; }
        assert!(daemon.0.try_wait().unwrap().is_none(), "{}", std::fs::read_to_string(&log).unwrap());
        assert!(started.elapsed() < Duration::from_secs(5), "private daemon did not become ready");
        std::thread::sleep(Duration::from_millis(2));
    }
    let run = |input: &[u8]| {
        let mut child = Command::new(binary).env("CCTX_HOME", &home)
            .arg("shared-mcp").stdin(Stdio::piped())
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        if let Err(error) = child.stdin.take().unwrap().write_all(input) {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        }
        child.wait_with_output().unwrap()
    };
    let oversized = run(&vec![b'a'; 1024 * 1024 + 2]);
    assert!(!oversized.status.success());
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("MCP input exceeds 1 MiB"));
    let input = b"invalid\n{\"jsonrpc\":\"2.0\",\"id\":\"x\",\"method\":\"ping\"}\n";
    let output = run(input);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let values: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(values[0]["error"]["code"], -32700);
    assert_eq!(values[1]["id"], "x");
}

#[cfg(unix)]
#[test]
fn daemon_starts_while_a_client_probes_its_lock_but_not_beside_another_daemon() {
    use fs2::FileExt;
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("state");
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let start = || Command::new(env!("CARGO_BIN_EXE_cctx")).env("CCTX_HOME", &home)
        .env_remove("CCTX_IO_GUARD").env_remove("CCTX_MEMORY_GUARD")
        .arg("daemon").stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    // Clients hold a shared lock for a moment when they check whether a daemon is alive.
    let probe = std::fs::File::create(home.join("daemon.lock")).unwrap();
    FileExt::lock_shared(&probe).unwrap();
    let mut daemon = PrivateDaemon(start());
    std::thread::sleep(Duration::from_millis(60));
    FileExt::unlock(&probe).unwrap();
    let started = Instant::now();
    while !home.join("daemon.sock").exists() && started.elapsed() < Duration::from_secs(5) {
        assert!(daemon.0.try_wait().unwrap().is_none(), "daemon gave up on a momentary probe");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(daemon.0.try_wait().unwrap().is_none());

    let second = start().wait_with_output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("daemon already active"));
}

#[test]
fn shared_mcp_coerces_subagent_aliases_off_by_one_ranges_and_mixed_hidden_paths() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let lines: String = (1..=60).map(|i| format!("line {i}\n")).collect();
    std::fs::write(repo.join("src/lib.rs"), lines).unwrap();
    let ws = code_context::workspace::Workspace::new(
        &repo,
        vec![".".into()],
        vec!["*.rs".into()],
    )
    .unwrap();

    // 1. Off-by-one pagination (start=51, end=50) expands forward instead of swapping to 50..51
    let read_res = code_context::mcp::call(
        &ws,
        "code_read",
        json!({
            "ranges": [
                {"path": "src/lib.rs", "start": "51", "end": "50"},
                {"path": "src/lib.rs", "start": 51, "end": 60}
            ]
        }),
    )
    .unwrap();
    let arr = read_res.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["start"], 51);
    assert_eq!(arr[0]["end"], 60);

    // 2. Context clamps limit=100 -> 64 and radius="120" -> 100
    let ctx_res = code_context::mcp::call(
        &ws,
        "code_context",
        json!({
            "query": "line 10",
            "limit": "100",
            "radius": "120",
            "isRegexp": "false"
        }),
    )
    .unwrap();
    assert_eq!(ctx_res["search"]["total_matches"], 1);

    // 3. Claude Grep idioms: `code_grep` with positive `radius` auto-promotes to `code_context`,
    //    and `output_mode`/`type`/`-n` normalize cleanly without `deny_unknown_fields` errors.
    let promoted = code_context::mcp::call(
        &ws,
        "code_grep",
        json!({
            "pattern": "line 15|line 45",
            "regex": true,
            "radius": 2,
            "output_mode": "content",
            "type": "rs",
            "-n": true
        }),
    )
    .unwrap();
    assert_eq!(promoted["search"]["total_matches"], 2);
    assert!(!promoted["snippets"].as_array().unwrap().is_empty());

    let files_mode = code_context::mcp::call(
        &ws,
        "code_grep",
        json!({
            "pattern": "line 10",
            "output_mode": "files_with_matches",
            "type": "rust"
        }),
    )
    .unwrap();
    assert_eq!(files_mode["matches"].as_array().unwrap().len(), 1);

    // 4. Claude `code_read` shorthand: top-level `path` or sticky path propagates into `ranges`.
    let shared_read = code_context::mcp::call(
        &ws,
        "code_read",
        json!({
            "path": "src/lib.rs",
            "ranges": [
                {"start": 1, "end": 5},
                {"start": 50, "end": 55}
            ]
        }),
    )
    .unwrap();
    let shared_arr = shared_read.as_array().unwrap();
    assert_eq!(shared_arr.len(), 2);
    assert_eq!(shared_arr[0]["path"], "src/lib.rs");
    assert_eq!(shared_arr[1]["path"], "src/lib.rs");
}

#[test]
fn shared_mcp_initializes_without_daemon_negotiates_version_and_supports_content_length_and_init_cli() {
    use std::io::{BufRead, BufReader, Read, Write};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("cctx-home");
    let fake_user_home = temp.path().join("user-home");
    let repo = fake_user_home.join("dev/demo");
    let subdir = repo.join("packages/sub");
    std::fs::create_dir_all(&subdir).unwrap();
    let git_init = Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&repo)
        .output()
        .unwrap();
    assert!(git_init.status.success());
    std::fs::write(subdir.join("app.rs"), "pub fn init_ready_probe() -> usize { 42 }\n").unwrap();
    let binary = env!("CARGO_BIN_EXE_cctx");

    // 1. Start shared-mcp BEFORE any daemon exists and with cwd = $HOME:
    //    initialize + tools/list must succeed, negotiate protocolVersion, support Content-Length,
    //    and never bind $HOME into MCP instructions.
    let mut mcp_proc = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &fake_user_home)
        .env("CCTX_NO_AUTO_START", "1")
        .current_dir(&fake_user_home)
        .arg("shared-mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp_proc.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp_proc.stdout.take().unwrap());

    let init_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {}
        }
    }))
    .unwrap();
    write!(
        stdin,
        "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
        init_body.len()
    )
    .unwrap();
    stdin.write_all(&init_body).unwrap();
    stdin.flush().unwrap();

    let mut hdr_line = String::new();
    stdout.read_line(&mut hdr_line).unwrap();
    assert!(hdr_line.starts_with("Content-Length: "), "expected Content-Length reply, got {hdr_line:?}");
    let reply_len: usize = hdr_line["Content-Length: ".len()..].trim().parse().unwrap();
    let mut sep_line = String::new();
    stdout.read_line(&mut sep_line).unwrap();
    assert_eq!(sep_line, "\r\n");
    let mut reply_buf = vec![0_u8; reply_len];
    stdout.read_exact(&mut reply_buf).unwrap();
    let init_reply: serde_json::Value = serde_json::from_slice(&reply_buf).unwrap();
    assert_eq!(init_reply["result"]["protocolVersion"], "2024-11-05");
    let instructions = init_reply["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("root=<abs_root>"), "unexpected home root binding: {instructions}");

    // 2. Now start private daemon and run `cctx --root <repo> init` (idempotent CLI initialization).
    struct DaemonGuard(std::process::Child);
    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut daemon_child = DaemonGuard(
        Command::new(binary)
            .env("CCTX_HOME", &home)
            .env("HOME", &fake_user_home)
            .env_remove("CCTX_IO_GUARD")
            .env_remove("CCTX_MEMORY_GUARD")
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wait_start = Instant::now();
    loop {
        if Command::new(binary).env("CCTX_HOME", &home).arg("ping").output().unwrap().status.success() {
            break;
        }
        assert!(daemon_child.0.try_wait().unwrap().is_none());
        assert!(wait_start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }

    let refused_home = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &fake_user_home)
        .arg("--root")
        .arg(&fake_user_home)
        .arg("init")
        .output()
        .unwrap();
    assert!(!refused_home.status.success(), "cctx init must refuse $HOME without --allow-root-scope");

    let init_first = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &fake_user_home)
        .arg("--root")
        .arg(&repo)
        .arg("init")
        .output()
        .unwrap();
    assert!(init_first.status.success(), "{}", String::from_utf8_lossy(&init_first.stderr));
    let init_json: serde_json::Value = serde_json::from_slice(&init_first.stdout).unwrap();
    assert_eq!(init_json["initialized"], true);
    assert_eq!(init_json["registration"], "registered");
    assert_eq!(init_json["daemon_ready"], true);

    let init_second = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &fake_user_home)
        .arg("--root")
        .arg(&repo)
        .arg("init")
        .output()
        .unwrap();
    assert!(init_second.status.success());
    let init_json2: serde_json::Value = serde_json::from_slice(&init_second.stdout).unwrap();
    assert_eq!(init_json2["registration"], "existing");

    // Unauthorized nested Git repo beneath registered `repo` (while allow_worktrees=false) must NOT bypass policy
    let unauthorized_nested = repo.join("nested-untrusted");
    std::fs::create_dir_all(&unauthorized_nested).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&unauthorized_nested)
            .output()
            .unwrap()
            .status
            .success()
    );
    let refused_nested = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &fake_user_home)
        .arg("--root")
        .arg(&unauthorized_nested)
        .arg("init")
        .output()
        .unwrap();
    assert!(
        !refused_nested.status.success(),
        "cctx init must refuse unauthorized nested git repo beneath registered parent"
    );

    // Authorize worktrees on repo and verify code_warm_hint on a subdirectory of allow_worktrees=true queues/warms cleanly
    let auth_out = Command::new(binary)
        .env("CCTX_HOME", &home)
        .arg("--root")
        .arg(&repo)
        .arg("authorize-worktrees")
        .output()
        .unwrap();
    assert!(auth_out.status.success());

    // 3. Using the SAME already-open shared-mcp process (which started when daemon was down & cwd=$HOME!),
    //    send a JSONL initialize with workspaceFolders pointing at subdir, then read app.rs without passing root!
    let repo_uri = format!("file://{}", subdir.display());
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "workspaceFolders": [{"uri": repo_uri, "name": "sub"}]
            }
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "code_read",
                "arguments": {
                    "ranges": [{"path": format!("{}/app.rs", subdir.display()), "start": 1, "end": 5}]
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut line2 = String::new();
    stdout.read_line(&mut line2).unwrap();
    let resp2: serde_json::Value = serde_json::from_str(&line2).unwrap();
    assert_eq!(resp2["result"]["protocolVersion"], "2025-11-25");

    let mut line3 = String::new();
    stdout.read_line(&mut line3).unwrap();
    let resp3: serde_json::Value = serde_json::from_str(&line3).unwrap();
    assert_eq!(resp3["result"]["isError"], false, "expected lazy daemon connect + root inference to succeed: {resp3}");
    let resp3_text = resp3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(resp3_text.contains("init_ready_probe"));
    let footer_text = resp3["result"]["content"][1]["text"].as_str().unwrap();
    let footer_json: serde_json::Value =
        serde_json::from_str(footer_text.strip_prefix("CCTX_TRACE ").expect("expected CCTX_TRACE footer")).unwrap();
    assert!(footer_json["total_ms"].as_f64().is_some_and(|ms| ms >= 0.0), "expected numeric total_ms in CCTX_TRACE footer: {footer_json}");

    drop(stdin);
    let status = mcp_proc.wait().unwrap();
    assert!(status.success());

    // 4. Blackhole / unresponsive daemon socket MUST NOT block MCP `initialize` or `tools/list`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let hung_home = temp.path().join("hung-cctx-home");
        std::fs::create_dir_all(&hung_home).unwrap();
        std::fs::set_permissions(&hung_home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let hung_sock = hung_home.join("daemon.sock");
        let blackhole = std::os::unix::net::UnixListener::bind(&hung_sock).unwrap();
        std::fs::set_permissions(&hung_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _accepted_holder = std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in blackhole.incoming().take(2).flatten() {
                held.push(conn);
                std::thread::sleep(Duration::from_secs(5));
            }
        });
        let started = Instant::now();
        let mut hung_mcp = Command::new(binary)
            .env("CCTX_HOME", &hung_home)
            .env("HOME", &fake_user_home)
            .env("CCTX_NO_AUTO_START", "1")
            .current_dir(&repo)
            .arg("shared-mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut h_in = hung_mcp.stdin.take().unwrap();
        let mut h_out = BufReader::new(hung_mcp.stdout.take().unwrap());
        writeln!(
            h_in,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})
        )
        .unwrap();
        writeln!(h_in, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        h_in.flush().unwrap();
        let mut r1 = String::new();
        let mut r2 = String::new();
        h_out.read_line(&mut r1).unwrap();
        h_out.read_line(&mut r2).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "MCP initialize/tools/list blocked on unresponsive daemon: {:?}",
            started.elapsed()
        );
        let v1: serde_json::Value = serde_json::from_str(&r1).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&r2).unwrap();
        assert_eq!(v1["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(v2["result"]["tools"].as_array().unwrap().len(), 7);
        drop(h_in);
        let _ = hung_mcp.wait();
    }
}

#[test]
fn shared_mcp_live_session_dedup_files_superset_and_status_wiring() {
    use std::io::{BufRead, BufReader};

    let binary = env!("CARGO_BIN_EXE_cctx");
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("cctx-home");
    let user_home = temp.path().join("user-home");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let mut alpha = String::new();
    alpha.push_str("pub fn container() -> u32 {\n");
    for i in 2..=15 {
        if i == 8 {
            alpha.push_str("    let target_val = 42;\n");
        } else if i == 10 {
            alpha.push_str("    let other_val = 99;\n");
        } else {
            alpha.push_str(&format!("    let filler_{i} = {i};\n"));
        }
    }
    alpha.push_str("    target_val + other_val\n}\n");
    std::fs::write(repo.join("src/alpha.rs"), alpha).unwrap();
    std::fs::write(repo.join("src/beta.rs"), "pub fn beta_fn() -> u32 { 7 }\n").unwrap();

    let daemon_child = PrivateDaemon(
        Command::new(binary)
            .env("CCTX_HOME", &home)
            .env("HOME", &user_home)
            .env_remove("CCTX_IO_GUARD")
            .env_remove("CCTX_MEMORY_GUARD")
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wait_start = Instant::now();
    loop {
        if Command::new(binary)
            .env("CCTX_HOME", &home)
            .arg("ping")
            .output()
            .unwrap()
            .status
            .success()
        {
            break;
        }
        assert!(wait_start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let init_status = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &user_home)
        .arg("--root")
        .arg(&repo)
        .arg("init")
        .status()
        .unwrap();
    assert!(init_status.success());

    let mut mcp = Command::new(binary)
        .env("CCTX_HOME", &home)
        .env("HOME", &user_home)
        .current_dir(&repo)
        .arg("shared-mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap());
    let root_str = repo.canonicalize().unwrap().to_string_lossy().into_owned();

    let mut send = |req: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let _ = send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}));
    let _ = send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"code_sync","arguments":{"root":root_str}}}));

    // 1. files_cache + project_superset narrowed path query
    let f1 = send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"code_files","arguments":{"root":root_str,"glob":"*.rs"}}}));
    let f1_text = f1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(f1_text.contains("src/alpha.rs") && f1_text.contains("src/beta.rs"), "{f1_text}");
    let f2 = send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"code_files","arguments":{"root":root_str,"glob":"*.rs","paths":["src"]}}}));
    let f2_text = f2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(f2_text.contains("src/alpha.rs") && f2_text.contains("src/beta.rs"), "{f2_text}");

    // 2. code_context repeat is elided across turns (via daemon OVERLAP_READ or session guard SESSION_DEDUP_SNIPPET)
    let c1 = send(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"code_context","arguments":{"root":root_str,"pattern":"target_val","radius":16}}}));
    let c1_text = c1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!c1_text.contains("SESSION_DEDUP_SNIPPET") && !c1_text.contains("OVERLAP_READ:"), "{c1_text}");
    let c2 = send(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"code_context","arguments":{"root":root_str,"pattern":"target_val","radius":16}}}));
    let c2_text = c2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        (c2_text.contains("OVERLAP_READ:") || c2_text.contains("SESSION_DEDUP_SNIPPET"))
            && c2_text.contains("unchanged lines"),
        "expected cross-turn dedup on repeat context: {c2_text}"
    );
    let c3 = send(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"code_context","arguments":{"root":root_str,"pattern":"other_val","radius":16}}}));
    let c3_text = c3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!c3_text.contains("SESSION_DEDUP_SNIPPET"), "different focus line must not be stubbed by session guard: {c3_text}");

    // 3. code_read is never stubbed by session context dedup
    let _r1 = send(json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"code_read","arguments":{"root":root_str,"ranges":[{"path":"src/alpha.rs","start":1,"end":17}]}}}));
    let r2 = send(json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"code_read","arguments":{"root":root_str,"ranges":[{"path":"src/alpha.rs","start":1,"end":17}]}}}));
    let r2_text = r2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!r2_text.contains("SESSION_DEDUP_SNIPPET"), "code_read must never be session-dedup stubbed: {r2_text}");

    // 4. code_status exposes cold_start_planner monorepo_scoping_recommended & query_cache active_entries
    let st = send(json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"code_status","arguments":{"root":root_str}}}));
    let st_text = st["result"]["content"][0]["text"].as_str().unwrap();
    assert!(st_text.contains("\"monorepo_scoping_recommended\":false"), "{st_text}");
    assert!(st_text.contains("\"active_entries\":"), "{st_text}");

    drop(stdin);
    let _ = mcp.wait();
    drop(daemon_child);
}

#[test]
fn antigravity_profile_uses_slim_schema_and_20kib_inline_budget() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("cctx-home");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    // Create a ~12 KiB file (> 7.4 KiB default cap, < 20 KiB Antigravity cap).
    let mut big = String::new();
    for i in 1..=200 {
        big.push_str(&format!(
            "pub fn generated_item_{i:03}(arg: usize) -> usize {{ arg.saturating_add({i}) }} // padding line\n"
        ));
    }
    big.push_str("pub fn realistic_multi_line_fn(mut x: usize) -> usize {\n");
    for step in 1..=22 {
        big.push_str(&format!("    x = x.saturating_add({step});\n"));
    }
    big.push_str("    x\n}\n");
    assert!(big.len() > 10_000 && big.len() < 20_000);
    std::fs::write(repo.join("src/big.rs"), &big).unwrap();

    let bin = env!("CARGO_BIN_EXE_cctx");
    let daemon_child = std::process::Command::new(bin)
        .env("CCTX_HOME", &home)
        .arg("daemon")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _daemon_guard = KillOnDrop(daemon_child);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ping = std::process::Command::new(bin)
            .env("CCTX_HOME", &home)
            .arg("ping")
            .output()
            .unwrap();
        if ping.status.success() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "daemon did not become ready");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let reg = std::process::Command::new(bin)
        .env("CCTX_HOME", &home)
        .args(["--root", repo.to_str().unwrap(), "register"])
        .output()
        .unwrap();
    assert!(reg.status.success(), "{}", String::from_utf8_lossy(&reg.stderr));
    let sync = std::process::Command::new(bin)
        .env("CCTX_HOME", &home)
        .args(["--root", repo.to_str().unwrap(), "sync"])
        .output()
        .unwrap();
    assert!(sync.status.success(), "{}", String::from_utf8_lossy(&sync.stderr));

    let mut mcp = std::process::Command::new(bin)
        .env("CCTX_HOME", &home)
        .env("CCTX_CLIENT_PROFILE", "antigravity")
        .arg("shared-mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(mcp.stdout.take().unwrap());
    let mut send = |req: serde_json::Value| -> serde_json::Value {
        use std::io::{BufRead, Write};
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let init = send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"antigravity","version":"1"}}}));
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(!instructions.contains("cctxNative"), "Antigravity instructions should not contain VS Code cctxNative noise: {instructions}");
    assert!(instructions.len() < 600, "Antigravity instructions should stay concise: len={}", instructions.len());

    let listed = send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    for tool in tools {
        let desc = tool["description"].as_str().unwrap_or("");
        assert!(!desc.contains("cctxNative"), "Antigravity tool description should omit cctxNative: {desc}");
    }

    // Reading 100 lines (~10 KiB > 7.4 KiB default cap, < 10.8 KiB Antigravity JSON cap) succeeds without truncation.
    let read_ok = send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"code_read","arguments":{"root":repo.to_str().unwrap(),"ranges":[{"path":"src/big.rs","start":1,"end":100}]}}}));
    assert_eq!(read_ok["result"]["isError"], false);
    let text_ok = read_ok["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text_ok.len() > 7_400 && text_ok.len() <= 10_800, "expected 7.4..10.8KiB JSON payload without truncation, got {}B", text_ok.len());
    assert!(!text_ok.contains("inline budget (<"), "should not truncate ~10KiB JSON read under 10.8KiB Antigravity cap: {text_ok}");

    // Reading 200 lines (1..200, ~19 KiB) is cleanly capped <= 10.8 KiB JSON (which compacts safely below 9.6 KiB plain text).
    let read_capped = send(json!({"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":"code_read","arguments":{"root":repo.to_str().unwrap(),"ranges":[{"path":"src/big.rs","start":1,"end":200}]}}}));
    assert_eq!(read_capped["result"]["isError"], false);
    let text_capped = read_capped["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text_capped.len() <= 11_000, "Antigravity JSON payload must stay under 10.8KiB budget, got {}B", text_capped.len());
    assert!(text_capped.contains("inline budget (<"), "expected clean pagination notice: {text_capped}");

    // .gemini scratch root is rejected explicitly as host scratch.
    let gemini_dir = dir.path().join(".gemini/antigravity/brain/conv-1");
    std::fs::create_dir_all(&gemini_dir).unwrap();
    let scratch = send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"code_files","arguments":{"root":gemini_dir.to_str().unwrap(),"glob":"*"}}}));
    assert_eq!(scratch["result"]["isError"], true);
    let scratch_text = scratch["result"]["content"][0]["text"].as_str().unwrap();
    assert!(scratch_text.contains("UNREGISTERED_SCRATCH_ROOT"), "{scratch_text}");

    // code_context omits radius -> Antigravity defaults to radius=15:
    // 1) Definition hit activates smart asymmetric clamping (1 line above, 5 lines below: 200..206 instead of symmetric 198..204).
    let ctx_def = send(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"code_context","arguments":{"root":repo.to_str().unwrap(),"pattern":"realistic_multi_line_fn"}}}));
    assert_eq!(ctx_def["result"]["isError"], false);
    let ctx_def_val: serde_json::Value = serde_json::from_str(ctx_def["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ctx_def_val["snippets"][0]["start"], 200);
    assert_eq!(ctx_def_val["snippets"][0]["end"], 206);

    // 2) Body/non-definition hit gets full radius=15 context (>=20 lines) instead of 7 lines.
    let ctx_body = send(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"code_context","arguments":{"root":repo.to_str().unwrap(),"pattern":"x = x.saturating_add(12)"}}}));
    assert_eq!(ctx_body["result"]["isError"], false);
    let ctx_body_val: serde_json::Value = serde_json::from_str(ctx_body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let body_lines = ctx_body_val["snippets"][0]["lines"].as_array().unwrap().len();
    assert!(body_lines >= 20, "expected default radius=15 on body hit, got {body_lines}: {ctx_body_val}");

    drop(stdin);
    let _ = mcp.wait();
}
