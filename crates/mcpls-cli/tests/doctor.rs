//! Public checks for the one-shot language server setup command.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

#[expect(
    clippy::expect_used,
    reason = "a failed CLI fixture must stop the test"
)]
fn run(config: &Path, workdir: &Path, flags: &[&str], doctor_flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mcpls"))
        .env_remove("MCPLS_CONFIG")
        .env_remove("MCPLS_LOG")
        .env_remove("MCPLS_LOG_JSON")
        .env_remove("MCPLS_TRUST_PROJECT_CONFIG")
        .arg("--config")
        .arg(config)
        .args(flags)
        .arg("doctor")
        .args(doctor_flags)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .output()
        .expect("run mcpls doctor")
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("expected a JSON doctor report ({error}): {output:?}"))
}

#[test]
fn doctor_reports_missing_refused_and_inapplicable_servers() {
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config = state.path().join("mcpls.toml");
    fs::write(
        &config,
        r#"
[[lsp_servers]]
language_id = "ghost"
command = "mcpls-doctor-missing-executable"
heuristics = { project_markers = ["absent.marker"] }

[[lsp_servers]]
language_id = "ghost"
command = "mcpls-doctor-missing-executable"
"#,
    )
    .unwrap();

    let missing = run(&config, workspace.path(), &[], &[]);
    assert_eq!(missing.status.code(), Some(1));
    let missing = report(&missing);
    assert_eq!(missing["verdict"], "unhealthy");
    assert_eq!(missing["servers"][0]["applicability"], "not_applicable");
    assert_eq!(missing["servers"][1]["applicability"], "admitted");
    assert_eq!(missing["servers"][1]["executable"], Value::Null);
    assert_eq!(missing["servers"][1]["initialize"]["outcome"], "failed");

    let refused = run(
        &config,
        workspace.path(),
        &["--workspace-trust", "untrusted"],
        &[],
    );
    assert!(refused.status.success(), "{refused:?}");
    let refused = report(&refused);
    assert_eq!(refused["verdict"], "healthy");
    assert_eq!(refused["servers"][1]["applicability"], "refused");
    assert!(
        refused["servers"][1]["reason"]
            .as_str()
            .unwrap()
            .contains("--allow-server ghost")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_checks_the_selected_dispatcher_workspace_and_reaps_its_server() {
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let events_path = state.path().join("events.jsonl");
    let daemon = state.path().join("daemon.toml");
    let profile = state.path().join("profile.toml");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mcpls-core/tests/fixtures/dispatcher_lsp.py");
    fs::write(
        &profile,
        format!(
            "[[lsp_servers]]\nlanguage_id = 'python'\ncommand = 'python3'\nargs = [{fixture:?}, {events_path:?}]\ntimeout_seconds = 3\n"
        ),
    )
    .unwrap();
    fs::write(
        &daemon,
        format!(
            "[dispatcher]\nenabled = true\n[[dispatcher.workspaces]]\npath = {root:?}\nprofile = {profile:?}\n"
        ),
    )
    .unwrap();

    let missing = run(&daemon, state.path(), &[], &[]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(missing.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("doctor --workspace"));
    assert!(!events_path.exists());

    let selected = run(
        &daemon,
        state.path(),
        &[],
        &["--workspace", root.to_str().unwrap()],
    );
    assert!(selected.status.success(), "{selected:?}");
    let checked = report(&selected);
    assert_eq!(checked["verdict"], "healthy");
    let initialize = &checked["servers"][0]["initialize"];
    assert_eq!(initialize["outcome"], "succeeded");
    let tools = initialize["coverage"]["languages"][0]["tools"]
        .as_array()
        .unwrap();
    assert!(
        tools
            .iter()
            .any(|tool| tool["tool"] == "hover" && tool["status"] == "supported")
    );
    let events: Vec<Value> = fs::read_to_string(&events_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["cwd"], root.to_str().unwrap());
    let initialized = events
        .iter()
        .find(|row| row["event"] == "initialize")
        .unwrap();
    assert_eq!(
        initialized["params"]["workspaceFolders"][0]["uri"],
        format!("file://{}", root.display()),
    );
    for method in ["shutdown", "exit"] {
        assert!(events.iter().any(|row| row["method"] == method));
    }
    let pid = events[0]["pid"].as_u64().unwrap();
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}
