use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_STATE: AtomicUsize = AtomicUsize::new(0);

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn stdout_json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|err| {
            panic!("stdout is not JSON ({err}):\n{}", self.stdout);
        })
    }

    fn stderr_json(&self) -> Value {
        serde_json::from_str(&self.stderr).unwrap_or_else(|err| {
            panic!("stderr is not JSON ({err}):\n{}", self.stderr);
        })
    }
}

fn run(args: &[&str], stdin: &str, envs: &[(&str, &str)]) -> Run {
    let id = NEXT_STATE.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("muse-cli-contract-{}-{id}", std::process::id()));
    let state = dir.join("session.json");

    let mut command = Command::new(env!("CARGO_BIN_EXE_muse"));
    command
        .args(args)
        .arg("--state")
        .arg(&state)
        .env_remove("MUSE_MCP_STATE")
        .env_remove("MUSE_STATE")
        .env_remove("MUSE_MCP_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }

    let mut child = command.spawn().expect("spawn muse");
    if let Some(mut input) = child.stdin.take() {
        input.write_all(stdin.as_bytes()).expect("write stdin");
    }
    let output = child.wait_with_output().expect("wait for muse");
    let _ = std::fs::remove_dir_all(&dir);

    Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run_json(args: &[&str]) -> Run {
    run(args, "", &[])
}

#[test]
fn version_and_help_honour_the_global_json_switch() {
    let version = run_json(&["version", "--json"]);
    assert_eq!(version.code, Some(0));
    assert_eq!(version.stdout_json()["name"], "muse");
    assert!(version.stdout_json()["version"].is_string());
    assert!(version.stderr.is_empty());
    let leading = run_json(&["--json", "version"]);
    assert_eq!(leading.code, Some(0));
    assert_eq!(
        leading.stdout_json()["version"],
        version.stdout_json()["version"]
    );

    let help = run_json(&["help", "--json"]);
    assert_eq!(help.code, Some(0));
    let help_doc = help.stdout_json();
    assert_eq!(help_doc["name"], "muse");
    assert!(help_doc["help"]
        .as_str()
        .expect("help text")
        .contains("--stdin"));
    assert!(help.stderr.is_empty());
}

#[test]
fn tools_and_slash_list_have_json_shapes() {
    let tools = run_json(&["tools", "--json"]);
    assert_eq!(tools.code, Some(0));
    let names = tools.stdout_json()["tools"]
        .as_array()
        .expect("tools array")
        .clone();
    assert!(names.iter().any(|name| name == "muse_status"));
    assert!(tools.stderr.is_empty());

    let slash = run_json(&["slash", "--list", "--json"]);
    assert_eq!(slash.code, Some(0));
    let commands = slash.stdout_json()["commands"]
        .as_array()
        .expect("commands array")
        .clone();
    assert!(commands.iter().any(|entry| entry["name"] == "/status"));
    assert!(slash.stderr.is_empty());
}

#[test]
fn usage_errors_are_json_on_stderr_with_exit_code_2() {
    let output = run_json(&["fs", "ls", "--json", "--bogus"]);
    assert_eq!(output.code, Some(2));
    assert!(output.stdout.is_empty(), "stdout was: {}", output.stdout);
    let error = output.stderr_json();
    assert_eq!(error["ok"], false);
    assert_eq!(error["error"]["code"], "usage");
    assert_eq!(error["error"]["exit_code"], 2);
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("--bogus"));
}

#[test]
fn without_json_the_error_stays_human_readable() {
    let output = run_json(&["rpc", "GET", "no-leading-slash"]);
    assert_eq!(output.code, Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        output.stderr.starts_with("Error: "),
        "stderr was: {}",
        output.stderr
    );
    assert!(!output.stderr.trim_start().starts_with('{'));
}

#[test]
fn local_file_errors_exit_1_and_auth_errors_exit_3() {
    let local = run_json(&[
        "rpc",
        "GET",
        "/x",
        "--json",
        "--json-file",
        "/no/such/file.json",
    ]);
    assert_eq!(local.code, Some(1));
    assert!(local.stdout.is_empty());
    let error = local.stderr_json();
    assert_eq!(error["error"]["code"], "local");
    assert_eq!(error["error"]["exit_code"], 1);

    let auth = run_json(&["quota", "--json"]);
    assert_eq!(auth.code, Some(3));
    assert!(auth.stdout.is_empty());
    let error = auth.stderr_json();
    assert_eq!(error["error"]["code"], "auth");
    assert_eq!(error["error"]["exit_code"], 3);
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("abra access token"));
}

#[test]
fn body_replaces_the_old_json_input_and_rejects_bad_json_as_usage() {
    let bad = run_json(&["rpc", "GET", "/x", "--json", "--body", "not-json"]);
    assert_eq!(bad.code, Some(2));
    assert!(bad.stdout.is_empty());
    let error = bad.stderr_json();
    assert_eq!(error["error"]["code"], "usage");
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("--body is not valid JSON"));

    let equals = run_json(&["rpc", "GET", "/x", "--json={\"a\":1}"]);
    assert_eq!(equals.code, Some(2));
    let error = equals.stderr_json();
    assert_eq!(error["error"]["code"], "usage");
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("--body"));

    let both = run_json(&[
        "rpc",
        "GET",
        "/x",
        "--json",
        "--body",
        "{}",
        "--json-file",
        "body.json",
    ]);
    assert_eq!(both.code, Some(2));
    let error = both.stderr_json();
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("--body or --json-file"));
}

#[test]
fn stdin_prompt_is_read_and_validated_before_network_work() {
    // With a non-empty stdin prompt, execution gets past prompt reading and
    // reaches the session-id validation (still before any network call).
    let with_prompt = run(
        &["chat", "--stdin", "--session", "not-a-uuid", "--json"],
        "hello from stdin\n",
        &[],
    );
    assert_eq!(with_prompt.code, Some(2));
    let error = with_prompt.stderr_json();
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("--session expects a lower-case session UUID"));

    let empty = run(&["chat", "--stdin", "--json"], "\n", &[]);
    assert_eq!(empty.code, Some(2));
    let error = empty.stderr_json();
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("needs a prompt"));

    let conflict = run(&["relay", "--stdin", "hello", "--json"], "world", &[]);
    assert_eq!(conflict.code, Some(2));
    let error = conflict.stderr_json();
    assert!(error["error"]["message"]
        .as_str()
        .expect("message")
        .contains("either a prompt argument or --stdin"));
}

#[test]
fn doctor_failure_exits_1_without_a_second_error_object() {
    // Force the bootstrap auth check to fail at connect time by pointing the
    // child at a closed local proxy; no external network is needed.
    let output = run(
        &["doctor", "--json"],
        "",
        &[
            ("HTTPS_PROXY", "http://127.0.0.1:1"),
            ("https_proxy", "http://127.0.0.1:1"),
            ("ALL_PROXY", "http://127.0.0.1:1"),
            ("all_proxy", "http://127.0.0.1:1"),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ],
    );
    assert_eq!(output.code, Some(1));
    assert!(output.stderr.is_empty(), "stderr was: {}", output.stderr);
    let report = output.stdout_json();
    assert_eq!(report["ok"], false);
    assert!(report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .any(|check| check["status"] == "fail"));
}
