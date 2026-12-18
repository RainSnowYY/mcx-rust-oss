use std::io::Write;
use std::process::{Command, Stdio};

fn mcx_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mcx")
}

#[test]
fn nonexistent_cwd_flag_fails_non_zero() {
    let missing = std::env::temp_dir().join("mcx-definitely-does-not-exist-987654321");
    let _ = std::fs::remove_dir_all(&missing);
    let out = Command::new(mcx_bin())
        .args(["-C", &missing.to_string_lossy()])
        .stdin(Stdio::null())
        .output()
        .expect("run mcx");
    assert!(
        !out.status.success(),
        "expected non-zero exit for nonexistent -C dir"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("不存在"),
        "expected clear error on stderr, got: {}",
        stderr
    );
}

#[test]
fn non_tty_pipe_without_api_key_fails_fast_without_wizard() {
    let empty_home = std::env::temp_dir().join(format!("mcx-empty-home-{}", std::process::id()));
    let empty_ws = std::env::temp_dir().join(format!("mcx-empty-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty_home);
    let _ = std::fs::remove_dir_all(&empty_ws);
    std::fs::create_dir_all(&empty_home).unwrap();
    std::fs::create_dir_all(&empty_ws).unwrap();

    let mut child = Command::new(mcx_bin())
        .args(["-C", &empty_ws.to_string_lossy()])
        .env("HOME", &empty_home)
        .env("USERPROFILE", &empty_home)
        .env_remove("MINICODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcx");

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "/status");
    }

    let out = child.wait_with_output().expect("wait mcx");
    let _ = std::fs::remove_dir_all(&empty_home);
    let _ = std::fs::remove_dir_all(&empty_ws);

    assert!(
        !out.status.success(),
        "non-TTY without key must fail fast non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("API Key"),
        "expected missing API key error on stderr, got: {}",
        stderr
    );
    assert!(
        stderr.contains("--save-config") && stderr.contains("baseUrl"),
        "expected actionable agent setup hint on stderr, got: {}",
        stderr
    );
}

#[test]
fn help_documents_standalone_config_and_agent_flags() {
    let out = Command::new(mcx_bin())
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .expect("run mcx --help");
    assert!(out.status.success(), "--help must succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "--save-config",
        "--show-config",
        "--test-config",
        "--setup",
        "mcx.json",
        "baseUrl",
        "apiKey",
        "api.deepseek.com/v1",
        "api.openai.com/v1",
    ] {
        assert!(
            stdout.contains(needle),
            "--help missing `{}`:\n{}",
            needle,
            stdout
        );
    }
}

#[test]
fn save_show_and_test_config_roundtrip_without_local_gateway() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
    let port = listener.local_addr().unwrap().port();

    let server = std::thread::spawn(move || {
        // Serve 2 requests: 1 valid auth, 1 invalid auth
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line.trim().is_empty() {
                    break;
                }
                headers.push(line);
            }
            let authorized = headers
                .iter()
                .any(|h| h.to_ascii_lowercase().contains("authorization: bearer sk-friend-secret-9999"));
            let req_line = headers.first().map(String::as_str).unwrap_or("");
            let is_models = req_line.starts_with("GET /v1/models ");
            let resp = if authorized && is_models {
                let body = r#"{"data":[{"id":"deepseek-chat","context_length":64000}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"error":{"message":"invalid api key"}}"#;
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let empty_home = std::env::temp_dir().join(format!("mcx-setup-home-{}", std::process::id()));
    let empty_ws = std::env::temp_dir().join(format!("mcx-setup-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty_home);
    let _ = std::fs::remove_dir_all(&empty_ws);
    std::fs::create_dir_all(&empty_home).unwrap();
    std::fs::create_dir_all(&empty_ws).unwrap();

    // 1. Agent one-shot --save-config + --test-config (with accidental /chat/completions suffix)
    let raw_url = format!("http://127.0.0.1:{}/v1/chat/completions", port);
    let expected_url = format!("http://127.0.0.1:{}/v1", port);
    let out = Command::new(mcx_bin())
        .args([
            "-C",
            &empty_ws.to_string_lossy(),
            "--save-config",
            "--test-config",
            "--base-url",
            &raw_url,
            "--api-key",
            "sk-friend-secret-9999",
            "--model",
            "deepseek-chat",
        ])
        .env("HOME", &empty_home)
        .env("USERPROFILE", &empty_home)
        .env_remove("MINICODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("MINICODEX_BASE_URL")
        .env_remove("OPENAI_BASE_URL")
        .stdin(Stdio::null())
        .output()
        .expect("run mcx --save-config --test-config");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected success, stdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    assert!(
        !stdout.contains("sk-friend-secret-9999"),
        "raw API key must NEVER be echoed to stdout:\n{}",
        stdout
    );
    assert!(
        stdout.contains("sk-fri…9999") && stdout.contains("deepseek-chat") && stdout.contains("连接与鉴权成功"),
        "unexpected save+test output:\n{}",
        stdout
    );

    let saved_file = empty_home.join(".mcx").join("mcx.json");
    let saved_raw = std::fs::read_to_string(&saved_file).expect("read saved mcx.json");
    assert!(
        saved_raw.contains(&format!("\"baseUrl\": \"{}\"", expected_url)),
        "expected normalized baseUrl in saved file:\n{}",
        saved_raw
    );
    assert!(
        !empty_ws.join("mcx.json").exists() && !empty_ws.join("minicodex.json").exists(),
        "--save-config must NEVER write API key into repo-local cwd"
    );

    // 2. --show-config picks up saved global config cleanly
    let show = Command::new(mcx_bin())
        .args(["-C", &empty_ws.to_string_lossy(), "--show-config"])
        .env("HOME", &empty_home)
        .env("USERPROFILE", &empty_home)
        .env_remove("MINICODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::null())
        .output()
        .expect("run mcx --show-config");
    assert!(show.status.success());
    let show_out = String::from_utf8_lossy(&show.stdout);
    assert!(
        show_out.contains("[ACTIVE]") && show_out.contains(&expected_url) && show_out.contains("sk-fri…9999"),
        "unexpected --show-config output:\n{}",
        show_out
    );

    // 3. --test-config with bad key fails non-zero with clear 401 diagnosis
    let bad = Command::new(mcx_bin())
        .args([
            "-C",
            &empty_ws.to_string_lossy(),
            "--test-config",
            "--api-key",
            "sk-wrong-key",
        ])
        .env("HOME", &empty_home)
        .env("USERPROFILE", &empty_home)
        .env_remove("MINICODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::null())
        .output()
        .expect("run mcx --test-config bad key");
    assert!(!bad.status.success(), "bad key must fail non-zero");
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains("401"),
        "expected HTTP 401 diagnosis, got:\n{}",
        bad_err
    );

    let _ = server.join();
    let _ = std::fs::remove_dir_all(&empty_home);
    let _ = std::fs::remove_dir_all(&empty_ws);
}
