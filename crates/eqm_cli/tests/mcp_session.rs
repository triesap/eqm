//! Native stdio session and explicit snapshot refresh.

#[path = "../src/test_support.rs"]
#[allow(dead_code)] // The shared fixtures also serve other CLI test families.
mod test_support;

use eqm_mcp::MCP_PROTOCOL_VERSION;
use eqm_protocol::{MAX_REPORT_JSON_BYTES, MCP_ERROR_SCHEMA};
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const IO_TIMEOUT: Duration = Duration::from_secs(45);
const UNIT: &str = "account.create.signup.identifier";
const CONTEXT_URI: &str = "eqm://v1/context/account.create.signup.identifier";
const FINDINGS_URI: &str = "eqm://v1/findings";

struct StdioFixture {
    child: Child,
    input: Option<ChildStdin>,
    output: Option<Receiver<io::Result<Vec<u8>>>>,
    reader: Option<JoinHandle<()>>,
    next_id: u32,
}

impl StdioFixture {
    fn start(root: &Path, audit: Option<&str>) -> Result<Self, Box<dyn Error>> {
        let mut command = command(root);
        command.args(["mcp", "serve"]);
        if let Some(path) = audit {
            command.args(["--allow-verify", "--audit-output", path]);
        }
        let mut session = Self::spawn(&mut command)?;
        let initialized = session.request(
            "initialize",
            json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
        )?;
        assert_eq!(
            initialized["result"]["protocolVersion"],
            MCP_PROTOCOL_VERSION
        );
        Ok(session)
    }

    fn spawn(command: &mut Command) -> Result<Self, Box<dyn Error>> {
        let mut session = Self {
            child: command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
            input: None,
            output: None,
            reader: None,
            next_id: 0,
        };
        session.input = session.child.stdin.take();
        let mut output = BufReader::new(session.child.stdout.take().ok_or("stdio output pipe")?);
        let (send, receive) = sync_channel(1);
        session.output = Some(receive);
        session.reader = Some(thread::spawn(move || {
            loop {
                let mut frame = Vec::new();
                let read = output
                    .by_ref()
                    .take((MAX_REPORT_JSON_BYTES + 1) as u64)
                    .read_until(b'\n', &mut frame);
                let response = match read {
                    Ok(0) => break,
                    Ok(length) if length <= MAX_REPORT_JSON_BYTES && frame.ends_with(b"\n") => {
                        Ok(frame)
                    }
                    Ok(_) => Err(io::Error::other("incomplete or oversized MCP response")),
                    Err(error) => Err(error),
                };
                let failed = response.is_err();
                if send.send(response).is_err() || failed {
                    break;
                }
            }
        }));
        Ok(session)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        self.next_id += 1;
        let id = self.next_id;
        let input = self.input.as_mut().ok_or("stdio input pipe")?;
        serde_json::to_writer(
            &mut *input,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )?;
        input.write_all(b"\n")?;
        input.flush()?;
        let response = self.receive()?;
        assert_eq!(response["id"], id);
        Ok(response)
    }

    fn receive(&self) -> Result<Value, Box<dyn Error>> {
        let frame = self
            .output
            .as_ref()
            .ok_or("stdio receive channel")?
            .recv_timeout(IO_TIMEOUT)??;
        Ok(serde_json::from_slice(&frame)?)
    }

    fn read(&mut self, uri: &str) -> Result<Value, Box<dyn Error>> {
        let response = self.request("resources/read", json!({"uri":uri}))?;
        let text = response["result"]["contents"][0]["text"]
            .as_str()
            .ok_or("resource reply")?;
        Ok(serde_json::from_str(text)?)
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, Box<dyn Error>> {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }

    fn shutdown(mut self) -> Result<(), Box<dyn Error>> {
        assert_eq!(
            self.request("eqm/shutdown", json!({}))?["result"],
            json!({})
        );
        // Keep stdin open to demonstrate that shutdown does not depend on EOF.
        assert!(self.wait_for_exit()?.success());
        Ok(())
    }

    fn wait_for_exit(&mut self) -> Result<ExitStatus, Box<dyn Error>> {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err("fixture child did not exit".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for StdioFixture {
    fn drop(&mut self) {
        drop(self.input.take());
        drop(self.output.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eqm"));
    command.current_dir(root).args([
        "--offline",
        "--config",
        "alternate.toml",
        "--policy",
        "consumer.critical_flow@1",
        "--profile",
        "audience.default@1=region:eu",
    ]);
    command
}

#[test]
fn native_stdio_retains_snapshot_until_explicit_restart() -> Result<(), Box<dyn Error>> {
    let repository = test_support::example_repository()?;
    let root = repository.path();
    fs::rename(root.join("eqm.toml"), root.join("alternate.toml"))?;
    fs::write(root.join("eqm.toml"), b"invalid default configuration")?;
    let capability = fs::read_to_string(root.join("eqm/contracts/account.create.toml"))?;
    for index in 0..34 {
        let id = format!("fixture.capability{index:02}");
        fs::write(
            root.join("eqm/contracts").join(format!("{id}.toml")),
            capability.replacen("account.create", &id, 1),
        )?;
    }

    let mut first = StdioFixture::start(root, None)?;
    let page = first.request("resources/list", json!({}))?;
    let cursor = page["result"]["nextCursor"]
        .as_str()
        .ok_or("first page continuation")?;
    assert_eq!(
        page["result"]["resources"].as_array().map(Vec::len),
        Some(64)
    );
    let rest = first.request("resources/list", json!({"cursor":cursor}))?;
    let rest = rest["result"].clone();
    assert!(
        rest["resources"]
            .as_array()
            .is_some_and(|resources| !resources.is_empty())
    );
    assert!(rest.get("nextCursor").is_none());
    let tools = first.request("tools/list", json!({}))?;
    assert_eq!(tools["result"]["tools"].as_array().map(Vec::len), Some(5));
    let context = first.read(CONTEXT_URI)?;
    let captured = &context["result"]["authority"]["capture"];
    assert_eq!(captured["policy"], "consumer.critical_flow@1");
    assert_eq!(captured["profiles"][0]["values"]["region"], "eu");
    let tool_context = first.tool("eqm_context", json!({"unit":UNIT}))?;
    assert_eq!(
        tool_context["result"]["structuredContent"]["result"],
        context["result"]
    );
    let findings = first.read(FINDINGS_URI)?;
    let check = first.tool("eqm_check", json!({}))?;
    assert_eq!(
        check["result"]["structuredContent"]["result"],
        findings["result"]
    );
    let mut cli = StdioFixture::spawn(command(root).args(["--format", "json", "check"]))?;
    drop(cli.input.take());
    let output = cli.receive()?;
    assert_eq!(cli.wait_for_exit()?.code(), Some(1));
    assert_eq!(output["workspace_digest"], findings["workspace_digest"]);
    assert_eq!(output["result"]["status"], findings["result"]["status"]);

    let diagnostic_schema = test_support::schema_validator(MCP_ERROR_SCHEMA)?;
    for tool in ["eqm_verify", "eqm_sign", "eqm_waive", "eqm_acquire"] {
        let reply = first.tool(tool, json!({"dry_run":true}))?;
        diagnostic_schema
            .validate(&reply)
            .map_err(|error| error.to_string())?;
        assert_eq!(reply["error"]["code"], -32601);
    }
    assert!(!root.join(".eqm").exists());

    let surface = root.join("eqm/contracts/auth.signup.identifier.toml");
    let source = fs::read_to_string(&surface)?;
    fs::write(
        &surface,
        source.replacen("Select signup identifier", "Refreshed signup identifier", 1),
    )?;
    assert_eq!(first.read(CONTEXT_URI)?, context);
    assert_eq!(first.read(FINDINGS_URI)?, findings);
    assert_eq!(
        first.request("resources/list", json!({"cursor":cursor}))?["result"],
        rest
    );
    first.shutdown()?;

    let mut refreshed = StdioFixture::start(root, None)?;
    let new_context = refreshed.read(CONTEXT_URI)?;
    assert_ne!(new_context["workspace_digest"], context["workspace_digest"]);
    assert!(
        new_context["result"]["authority"]
            .to_string()
            .contains("Refreshed signup identifier")
    );
    assert_eq!(
        new_context["result"]["authority"]["capture"]["policy"],
        "consumer.critical_flow@1"
    );
    assert_eq!(
        new_context["result"]["authority"]["capture"]["profiles"][0]["values"]["region"],
        "eu"
    );
    let rejected = refreshed.request("resources/list", json!({"cursor":cursor}))?;
    diagnostic_schema
        .validate(&rejected)
        .map_err(|error| error.to_string())?;
    assert_eq!(rejected["error"]["data"]["code"], "invalid_request");
    refreshed.shutdown()?;
    assert!(!root.join(".eqm").exists());
    Ok(())
}

#[test]
fn native_stdio_opt_in_audits_preview_only() -> Result<(), Box<dyn Error>> {
    let repository = test_support::example_repository()?;
    let root = repository.path();
    fs::rename(root.join("eqm.toml"), root.join("alternate.toml"))?;
    fs::create_dir_all(root.join(".eqm/audit"))?;
    let path = ".eqm/audit/native.jsonl";
    let mut session = StdioFixture::start(root, Some(path))?;
    let workspace = session.read("eqm://v1/workspace")?;
    let listed = session.request("tools/list", json!({}))?;
    assert_eq!(listed["result"]["tools"].as_array().map(Vec::len), Some(6));
    let denied = session.tool("eqm_verify", json!({"dry_run":false}))?;
    assert_eq!(denied["error"]["data"]["code"], "invalid_request");
    let preview = session.tool("eqm_verify", json!({"dry_run":true,"unit":UNIT}))?;
    let result = &preview["result"]["structuredContent"];
    assert_eq!(result["command"], "verify");
    assert_eq!(result["workspace_digest"], workspace["workspace_digest"]);
    assert!(result["result"]["plan"].is_object());
    session.shutdown()?;
    let audit = fs::read_to_string(root.join(path))?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0]["decision"], "admitted");
    assert_eq!(audit[1]["decision"], "result_returned");
    assert!(
        audit
            .iter()
            .all(|record| record["workspace_digest"] == workspace["workspace_digest"])
    );
    assert_eq!(fs::read_dir(root.join(".eqm"))?.count(), 1);
    Ok(())
}
