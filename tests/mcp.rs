use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Lines are read on a separate thread so a stalled server fails the test instead of
    /// hanging it.
    lines: Receiver<String>,
}

impl Server {
    fn start() -> Result<Self, Box<dyn Error>> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_venmo"))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("missing stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("missing stdout")?);
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin: Some(stdin),
            lines,
        })
    }

    fn send(&mut self, message: &Value) -> TestResult {
        let stdin = self.stdin.as_mut().ok_or("stdin already closed")?;
        writeln!(stdin, "{message}")?;
        stdin.flush()?;
        Ok(())
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let line = self.lines.recv_timeout(TIMEOUT)?;
        let response: Value = serde_json::from_str(&line)?;
        assert_eq!(response["id"], id);
        Ok(response)
    }

    fn initialize(&mut self) -> Result<Value, Box<dyn Error>> {
        let response = self.request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "venmo-cli-tests", "version": "0" },
            }),
        )?;
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))?;
        Ok(response)
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn wait_for_exit(&mut self) -> Result<ExitStatus, Box<dyn Error>> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() > deadline {
                return Err("the MCP server did not exit".into());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Reaps a server that a failed assertion left running; errors mean it already exited.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn serves_cli_commands_as_tools_and_exits_when_the_client_disconnects() -> TestResult {
    let mut server = Server::start()?;
    let initialized = server.initialize()?;
    assert_eq!(initialized["result"]["serverInfo"]["name"], "venmo");
    assert!(initialized["result"]["capabilities"]["tools"].is_object());

    let listed = server.request(2, "tools/list", json!({}))?;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .ok_or("missing tools")?
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"pay_user"));
    assert!(names.contains(&"auth_status"));
    assert!(!names.contains(&"auth_login"));

    let conflict = server.request(
        3,
        "tools/call",
        json!({
            "name": "pay_user",
            "arguments": {
                "recipient": "alice", "amount": "1", "note": "x", "yes": true, "dry_run": true,
            },
        }),
    )?;
    assert_eq!(conflict["result"]["isError"], true);
    let message = conflict["result"]["content"][0]["text"]
        .as_str()
        .ok_or("missing error text")?;
    assert!(message.contains("cannot be used with"), "{message}");

    let unknown = server.request(4, "tools/call", json!({ "name": "auth_login" }))?;
    assert_eq!(unknown["error"]["code"], -32602);

    server.close_stdin();
    assert!(server.wait_for_exit()?.success());
    Ok(())
}

#[test]
fn a_handshake_failure_does_not_echo_client_messages() -> TestResult {
    let sentinel = "sentinel-payment-note";
    let mut child = Command::new(env!("CARGO_BIN_EXE_venmo"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    // rmcp rejects any message other than `initialize` here and quotes it in its error.
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 7, "result": { "note": sentinel } })
    )?;
    drop(stdin);
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8(output.stderr)?;

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr.contains("before initializing the session"),
        "{stderr}"
    );
    assert!(!stderr.contains(sentinel), "{stderr}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn shuts_down_on_terminate_while_waiting_for_client_input() -> TestResult {
    use rustix::process::{Pid, Signal, kill_process};

    let mut server = Server::start()?;
    server.initialize()?;
    kill_process(Pid::from_child(&server.child), Signal::TERM)?;
    assert!(server.wait_for_exit()?.success());
    Ok(())
}
