//! Native host cancellation through the installed command dispatcher.

#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]

#[path = "../src/test_support.rs"]
#[allow(dead_code)] // The shared helper also serves other fixture families.
mod test_support;

use eqm_domain::Sha256Digest;
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn host_signals_cancel_a_real_cli_adapter_and_reap_the_worker() -> Result<(), Box<dyn Error>> {
    let repository = test_support::example_repository()?;
    let root = repository.path();
    let target = root.join("apps/android");
    fs::create_dir_all(&target)?;
    let script = b"#!/bin/sh\nprintf '%s' \"$$\" > started.pid\nexec /bin/sleep 12\n";
    let digest = Sha256Digest::hash_content(script).to_string();
    let executable = root
        .join(".eqm/adapters")
        .join(digest.trim_start_matches("sha256:"));
    fs::create_dir_all(executable.parent().ok_or("adapter parent")?)?;
    fs::write(&executable, script)?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    fs::write(
        root.join("eqm.lock"),
        format!(
            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/lock.schema.json\"\nversion = 1\n\n[[adapters]]\nid = \"adapter.test\"\nversion = \"1.0.0\"\nsource = \"https://example.com/adapters/test\"\nresolved = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndigest = \"{digest}\"\nprotocol = 1\n"
        ),
    )?;
    git(root, &["init", "-q"])?;
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:example/project.git",
        ],
    )?;
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "synthetic fixture",
        ],
    )?;

    let candidate_bin = root.join("candidate-bin");
    fs::create_dir(&candidate_bin)?;
    let candidate_git = candidate_bin.join("git");
    fs::write(
        &candidate_git,
        b"#!/bin/sh\nprintf ran > path-git-marker\nexit 1\n",
    )?;
    fs::set_permissions(candidate_git, fs::Permissions::from_mode(0o700))?;
    let preview = Command::new(env!("CARGO_BIN_EXE_eqm"))
        .args([
            "discover",
            "--adapter",
            "adapter.test",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ])
        .current_dir(root)
        .env_clear()
        .env("PATH", candidate_bin)
        .output()?;
    assert_eq!(preview.status.code(), Some(4));
    assert!(!target.join("started.pid").exists());
    assert!(!root.join("path-git-marker").exists());
    let preview: Value = serde_json::from_slice(&preview.stdout)?;
    let approval = preview["diagnostics"][0]["message"]
        .as_str()
        .and_then(|value| {
            value.strip_prefix(
                "adapter `adapter.test` invocation failed: discovery requires approval of plan ",
            )
        })
        .ok_or("preview approval digest")?;

    for signal in ["-INT", "-TERM", "-HUP"] {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_eqm"))
            .args([
                "discover",
                "--adapter",
                "adapter.test",
                "--target",
                "android",
                "--approve-plan",
                approval,
                "--format",
                "json",
                "--no-progress",
            ])
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let marker = target.join("started.pid");
        let deadline = Instant::now() + Duration::from_secs(8);
        let adapter_pid = loop {
            if let Ok(contents) = fs::read_to_string(&marker)
                && let Ok(pid) = contents.parse::<u32>()
                && pid > 0
            {
                break Some(pid.to_string());
            }
            if cli.try_wait()?.is_some() || Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let Some(adapter_pid) = adapter_pid else {
            let _ = cli.kill();
            let output = cli.wait_with_output()?;
            return Err(format!(
                "adapter never started: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        };
        let status = Command::new("/bin/kill")
            .args([signal, &cli.id().to_string()])
            .status()?;
        assert!(status.success());
        let cancelled_at = Instant::now();
        while cli.try_wait()?.is_none() && cancelled_at.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(5));
        }
        if cli.try_wait()?.is_none() {
            let _ = cli.kill();
        }
        let output = cli.wait_with_output()?;
        assert_eq!(
            output.status.code(),
            Some(130),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["diagnostics"][0]["code"], "EQM-E0701");
        assert!(report["result"].is_null());
        let process = Command::new("/bin/ps")
            .args(["-o", "pid=", "-p", &adapter_pid])
            .output()?;
        assert!(
            process.stdout.is_empty(),
            "owned adapter remained after CLI exit"
        );
        fs::remove_file(marker)?;
    }
    let explanation = Command::new(env!("CARGO_BIN_EXE_eqm"))
        .args(["explain", "EQM-E0701", "--format", "json", "--no-progress"])
        .current_dir(root)
        .output()?;
    assert!(explanation.status.success());
    assert!(String::from_utf8(explanation.stdout)?.contains("acquisition cancelled"));
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let output = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8(output.stderr)?.into());
    }
    Ok(())
}
