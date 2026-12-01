//! Regression oracles run through real MCP transports, Git, and an external LSP.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use rmcp::ServiceExt as _;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::Dispatcher;
use crate::config::ServerConfig;
use crate::mcp::{McplsServer, TOOLS_LIST_TOTAL_BUDGET_BYTES};

type Client = RunningService<rmcp::RoleClient, ()>;

struct Fixture {
    _temp: TempDir,
    main: PathBuf,
    linked: PathBuf,
    profile: PathBuf,
    events: PathBuf,
    config: ServerConfig,
}
impl Fixture {
    fn new(max: usize) -> Self {
        let temp = TempDir::new().unwrap();
        let main = temp.path().join("main");
        let linked = temp.path().join("linked tree");
        std::fs::create_dir(&main).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&main)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ]);
        git(&["worktree", "add", "--detach", linked.to_str().unwrap()]);
        for (root, marker) in [(&main, "AUTHORED MAIN"), (&linked, "AUTHORED LINKED")] {
            std::fs::write(root.join("marker"), marker).unwrap();
            std::fs::write(root.join("file.py"), "x = 1\n").unwrap();
        }
        let profile = temp.path().join("profile.toml");
        let events = temp.path().join("events.jsonl");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dispatcher_lsp.py");
        std::fs::write(&profile,format!("[[lsp_servers]]\nlanguage_id='python'\ncommand='/usr/bin/python3'\nargs=[{script:?},{events:?}]\nfile_patterns=['*.py']\n")).unwrap();
        let config:ServerConfig=toml::from_str(&format!("[dispatcher]\nenabled=true\nmax_resident_workspaces={max}\nreconcile_interval_seconds=1\nidle_timeout_seconds=1\n[[dispatcher.repositories]]\npath={main:?}\nprofile={profile:?}\n")).unwrap();
        Self {
            _temp: temp,
            main,
            linked,
            profile,
            events,
            config,
        }
    }
    fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.events)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
    fn configure_tsx(&self, explicit: bool) {
        let unrelated = std::fs::read_to_string(&self.profile).unwrap();
        let base = unrelated
            .replace("language_id='python'", "language_id='typescript'")
            .replace("['*.py']", "['*.ts','*.tsx']");
        let react = unrelated
            .replace("language_id='python'", "language_id='typescriptreact'")
            .replace("['*.py']", "['*.tsx']");
        let profile = if explicit {
            format!("{unrelated}{base}{react}")
        } else {
            format!("{unrelated}{base}")
        };
        std::fs::write(&self.profile, profile).unwrap();
    }
    fn configure_workspace_symbols(&self) {
        let python = std::fs::read_to_string(&self.profile).unwrap();
        let python = python.replace("]\nfile_patterns=", ",'file.py']\nfile_patterns=");
        let typescript = python
            .replace("language_id='python'", "language_id='typescript'")
            .replace("file.py", "file.ts")
            .replace(
                "['*.py']",
                "['*.ts']\nhandles=['hover','workspace_symbols']",
            );
        std::fs::write(&self.profile, format!("{typescript}{python}")).unwrap();
        std::fs::write(self.main.join("file.ts"), "const value = 1;\n").unwrap();
    }
    async fn wait_event(&self, event: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if self.events().iter().filter(|e| e["event"] == event).count() >= count {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    fn server(&self, dispatcher: Arc<Dispatcher>) -> McplsServer {
        self.static_server().with_dispatcher(dispatcher)
    }
    fn static_server(&self) -> McplsServer {
        McplsServer::new(
            Arc::new(crate::bridge::Translator::new()),
            Arc::new(tokio::sync::Mutex::new(
                crate::bridge::NotificationCache::new(),
            )),
            crate::bridge::WorkspaceRoots::default(),
            crate::mcp::SubscriptionRegistry::new(),
            self.config.project_config_status,
            self.config.mcp.clone(),
        )
    }
}
async fn connect(server: McplsServer) -> (Client, tokio::task::JoinHandle<()>) {
    let (client, server_io) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move {
        if let Ok(server) = server.serve(tokio::io::split(server_io)).await {
            let _ = server.waiting().await;
        }
    });
    let client = ().serve(tokio::io::split(client)).await.unwrap();
    (client, task)
}
async fn call(
    client: &Client,
    name: &str,
    args: Value,
) -> std::result::Result<Value, rmcp::ServiceError> {
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new(name.to_string())
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await?;
    Ok(result
        .structured_content
        .unwrap_or_else(|| json!({"content":result.content,"isError":result.is_error})))
}
fn hover(root: &Path) -> Value {
    json!({"file_path":root.join("file.py"),"line":1,"character":1})
}
fn error_code(error: rmcp::ServiceError, expected: &str) {
    match error {
        rmcp::ServiceError::McpError(error) => assert_eq!(error.data.unwrap()["code"], expected),
        other => panic!("expected {expected}, got {other:?}"),
    }
}

/// Files and ranges are selected on the action connection even when a
/// different server publishes the same source name for the diagnostics tool.
#[tokio::test]
async fn code_actions_use_their_own_recent_diagnostics_among_two_providers() {
    let fixture = Fixture::new(4);
    let common = std::fs::read_to_string(&fixture.profile).unwrap();
    let provider = |name: &str, handles: &str| {
        common
            .replace(
                "language_id='python'",
                &format!("language_id='python'\nname='{name}'"),
            )
            .replace(
                "]\nfile_patterns",
                &format!(", '{name}']\nhandles=[{handles}]\nfile_patterns"),
            )
    };
    let actions = provider("actions", "'hover','code_actions'");
    let diagnostics = provider("diagnostics", "'diagnostics'");
    std::fs::write(&fixture.profile, format!("{actions}{diagnostics}")).unwrap();
    std::fs::write(fixture.main.join(".action-context"), "").unwrap();
    let file = fixture.main.join("file.py");
    let other = fixture.main.join("other.py");
    std::fs::write(&other, "other = 1\n").unwrap();

    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    call(
        &client,
        "get_hover",
        json!({"file_path":other,"line":1,"character":1}),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let report = call(&client, "get_diagnostics", json!({"file_path":file}))
                .await
                .unwrap();
            if report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["code"] == "diagnostics:file.py")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let action_at_file = || {
        call(
            &client,
            "get_code_actions",
            json!({
                "file_path":file, "start_line":1, "start_character":1,
                "end_line":1, "end_character":2, "kind_filter":"quickfix",
            }),
        )
    };
    let response = action_at_file().await.unwrap();
    assert_eq!(
        response["actions"].as_array().unwrap().len(),
        1,
        "{response}"
    );
    assert_eq!(response["actions"][0]["title"], "actions:file.py");
    let frames = fixture.events();
    let received = frames
        .iter()
        .rev()
        .find(|row| row["method"] == "textDocument/codeAction")
        .unwrap();
    let context = &received["params"]["context"]["diagnostics"];
    assert_eq!(context.as_array().unwrap().len(), 1, "{context}");
    assert_eq!(context[0]["data"], json!({"provider":"actions"}));
    assert_eq!(
        context[0]["range"]["start"],
        json!({"line":0,"character":0})
    );

    for (source, expected) in [
        ("stale = 1\n", None),
        ("current = 1\n", Some("actions:file.py")),
        ("clear = 1\n", None),
    ] {
        std::fs::write(&file, source).unwrap();
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap();
        let reply = action_at_file().await.unwrap();
        let actions = reply["actions"].as_array().unwrap();
        let titles: Vec<_> = actions
            .iter()
            .map(|action| action["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, expected.into_iter().collect::<Vec<_>>(), "{source}");
    }

    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// TSX starts its routed provider from either file-scoped support or navigation.
#[tokio::test]
async fn cold_tsx_starts_the_routed_provider() {
    for explicit in [false, true] {
        let fixture = Fixture::new(4);
        fixture.configure_tsx(explicit);
        let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
        let (client, task) = connect(fixture.server(dispatcher.clone())).await;
        let provider = if explicit {
            "typescriptreact"
        } else {
            "typescript"
        };

        for (root, check_support) in [(&fixture.main, true), (&fixture.linked, false)] {
            let file = root.join("file.tsx");
            let target = root.join("target.ts");
            std::fs::write(
                &file,
                "import { value } from './target';\nconst view = <div>{value}</div>;\n",
            )
            .unwrap();
            std::fs::write(&target, "\nexport const value = 1;\n").unwrap();
            std::fs::write(root.join(".definition-target"), "target.ts\n").unwrap();

            let status = || {
                call(
                    &client,
                    "get_workspace_status",
                    json!({"workspace_path":root}),
                )
            };
            let cold = status().await.unwrap();
            assert!(
                cold["workspaces"][0]["servers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|server| server["state"] == "not_started"),
                "{cold}"
            );
            if check_support {
                let support = call(&client, "get_tool_support", json!({"file_path":file}))
                    .await
                    .unwrap();
                assert_eq!(support["basis"], "runtime");
                assert_eq!(support["languages"], json!(["typescriptreact"]));
                let tool = |name: &str| {
                    support["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|tool| tool["name"] == name)
                        .unwrap()
                };
                assert_eq!(tool("get_definition")["coverage"], "all");
                assert_eq!(tool("get_definition")["coverage_scope"], "language");
                let diagnostics = tool("get_workspace_diagnostics");
                assert_eq!(diagnostics["coverage"], "unknown");
                assert_eq!(diagnostics["coverage_scope"], "workspace");
                assert_eq!(
                    diagnostics["routes"][0],
                    json!({"server":"python","status":"initializing","languages":["python"]})
                );
                assert_eq!(
                    diagnostics["routes"][if explicit { 2 } else { 1 }],
                    json!({"server":provider,"status":"capability_not_advertised",
                        "capability":"diagnosticProvider.workspaceDiagnostics","languages":[provider]})
                );
            }
            let args = json!({"file_path":file,"line":2,"character":20});
            let result = call(&client, "get_definition", args.clone()).await.unwrap();
            assert_eq!(
                result["locations"][0]["uri"],
                url::Url::from_file_path(&target).unwrap().as_str()
            );
            assert_eq!(result["locations"][0]["range"]["start"]["line"], 2);
            let ready = status().await.unwrap();
            for server in ready["workspaces"][0]["servers"].as_array().unwrap() {
                if server["server"] == provider {
                    assert_eq!(server["state"], "ready", "{ready}");
                    assert!(server["pid"].as_u64().is_some_and(|pid| pid > 0), "{ready}");
                } else {
                    assert_eq!(server["state"], "not_started", "{ready}");
                }
            }
            let hierarchy = call(&client, "get_outgoing_calls", args).await.unwrap();
            let item = &hierarchy["calls"][0]["to"];
            let follow = call(&client, "get_outgoing_calls", json!({"item":item}))
                .await
                .unwrap();
            assert_eq!(follow["calls"][0]["to"]["data"], item["data"]);
        }
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}

/// A failed explicit React provider keeps its backoff and recovers on a direct retry.
#[tokio::test]
async fn cold_tsx_retries_the_explicit_provider_after_startup_failure() {
    let fixture = Fixture::new(4);
    fixture.configure_tsx(true);
    let file = fixture.main.join("file.tsx");
    let failure = fixture.main.join(".fail-start");
    std::fs::write(&file, "const view = <div />;\n").unwrap();
    std::fs::write(&failure, "").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let request = || {
        call(
            &client,
            "get_hover",
            json!({"file_path":file,"line":1,"character":7}),
        )
    };
    let status = || {
        call(
            &client,
            "get_workspace_status",
            json!({"workspace_path":fixture.main}),
        )
    };

    let retry_after = |error| {
        let rmcp::ServiceError::McpError(error) = error else {
            panic!("unexpected startup error: {error:?}");
        };
        let data = error.data.unwrap();
        assert_eq!(data["code"], "workspace_unavailable");
        assert_eq!(data["diagnostic"]["code"], "language_server_start_failed");
        data["retry_after_ms"].as_u64().unwrap()
    };
    assert!(retry_after(request().await.unwrap_err()) > 0);
    std::fs::remove_file(failure).unwrap();
    let delay = retry_after(request().await.unwrap_err());
    let failed = status().await.unwrap();
    let server = |status: &Value, id: &str, state: &str| {
        assert!(
            status["workspaces"][0]["servers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|server| { server["server"] == id && server["state"] == state }),
            "{status}"
        );
    };
    server(&failed, "typescriptreact", "failed");
    server(&failed, "typescript", "not_started");

    let recovered = tokio::time::timeout(Duration::from_secs(15), async {
        let mut delay = delay;
        loop {
            tokio::time::sleep(Duration::from_millis(delay + 1)).await;
            match request().await {
                Ok(result) => break result,
                Err(error) => delay = retry_after(error),
            }
        }
    })
    .await
    .unwrap();
    assert!(recovered.to_string().contains("AUTHORED MAIN"));
    let ready = status().await.unwrap();
    server(&ready, "typescriptreact", "ready");
    server(&ready, "typescript", "not_started");
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A catalog/status request must not start LSP, and identical relative paths must use their own worktree cwd.
#[tokio::test]
async fn lazy_catalog_and_worktree_isolation() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let before = client.peer().list_all_tools().await.unwrap();
    assert_eq!(before.len(), 39);
    let support = call(&client, "get_tool_support", json!({})).await.unwrap();
    assert_eq!(support["basis"], "configured");
    let tool = |name: &str| {
        support["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()
    };
    assert_eq!(tool("get_workspace_status")["coverage_scope"], "local");
    assert_eq!(tool("get_workspace_status")["coverage"], "always");
    assert_eq!(tool("get_hover")["coverage_scope"], "language");
    assert_eq!(
        tool("get_workspace_diagnostics"),
        &json!({"name":"get_workspace_diagnostics","coverage":"unknown","coverage_scope":"workspace",
            "routes":[{"server":"python","status":"initializing","languages":["python"]}]})
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.linked}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["state"], "discovered");
    assert_eq!(status["workspaces"][0]["health"], "healthy");
    assert!(status["workspaces"][0]["diagnostic"].is_null());
    assert!(status["workspaces"][0]["servers"][0]["diagnostic"].is_null());
    assert_eq!(fixture.events(), [] as [serde_json::Value; 0]);
    let first = call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    assert!(first.to_string().contains("AUTHORED MAIN"));
    let second = call(&client, "get_hover", hover(&fixture.linked))
        .await
        .unwrap();
    assert!(second.to_string().contains("AUTHORED LINKED"));
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        2
    );
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(client.peer().list_all_tools().await.unwrap()).unwrap()
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A move between worktrees fails before starting either language server.
#[tokio::test]
async fn file_move_preview_rejects_cross_worktree_destination() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let source = fixture.main.join("file.py");
    let destination = fixture.linked.join("moved.py");
    let original = std::fs::read(&source).unwrap();
    error_code(
        call(
            &client,
            "preview_file_move",
            json!({"file_path": source, "new_file_path": destination}),
        )
        .await
        .unwrap_err(),
        "workspace_invalid",
    );
    assert_eq!(fixture.events(), [] as [Value; 0]);
    assert_eq!(std::fs::read(source).unwrap(), original);
    assert!(!destination.exists());
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Absolute selectors are mandatory for fileless operations and cannot authorize a nested repository.
#[tokio::test]
async fn selectors_and_nested_repository_fail_closed() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    for (name, args) in [
        ("workspace_symbol_search", json!({"query":"x"})),
        ("get_server_logs", json!({})),
        ("get_server_messages", json!({})),
        ("restart_server", json!({"all":true})),
    ] {
        error_code(
            call(&client, name, args).await.unwrap_err(),
            "workspace_required",
        );
    }
    error_code(
        call(
            &client,
            "get_hover",
            json!({"file_path":"file.py","line":1,"character":1}),
        )
        .await
        .unwrap_err(),
        "workspace_invalid",
    );
    error_code(
        call(
            &client,
            "get_tool_support",
            json!({"file_path":fixture.main.join("file.py"),"workspace_path":fixture.linked}),
        )
        .await
        .unwrap_err(),
        "workspace_invalid",
    );
    let nested = fixture.main.join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&nested)
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(nested.join("file.py"), "x=1\n").unwrap();
    error_code(
        call(&client, "get_hover", hover(&nested))
            .await
            .unwrap_err(),
        "workspace_not_approved",
    );
    assert_eq!(fixture.events(), [] as [serde_json::Value; 0]);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Concurrent first callers share one externally observed server start; canceling one does not cancel the other.
#[tokio::test]
async fn first_start_survives_waiter_cancellation() {
    let fixture = Fixture::new(4);
    std::fs::write(fixture.main.join(".hold-start"), "").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let prototype = fixture.server(dispatcher.clone());
    let (first, first_task) = connect(prototype.for_new_session()).await;
    let (second, second_task) = connect(prototype.for_new_session()).await;
    let peer = first.peer().clone();
    let args = hover(&fixture.main);
    let waiter = tokio::spawn(async move {
        peer.call_tool(
            CallToolRequestParams::new("get_hover")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
    });
    fixture.wait_event("initialize", 1).await;
    let peer = second.peer().clone();
    let args = hover(&fixture.main);
    let survivor = tokio::spawn(async move {
        peer.call_tool(
            CallToolRequestParams::new("get_hover")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
    });
    waiter.abort();
    let _ = waiter.await;
    let status = call(&second, "get_workspace_status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["workspaces"][0]["state"], "starting");
    std::fs::remove_file(fixture.main.join(".hold-start")).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), survivor)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        serde_json::to_value(result)
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    dispatcher.shutdown().await;
    first.cancel().await.unwrap();
    second.cancel().await.unwrap();
    first_task.await.unwrap();
    second_task.await.unwrap();
}

/// An old outline generation cannot page a replacement after a service-profile change.
#[tokio::test]
async fn profile_reload_retires_continuations() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let first = call(
        &client,
        "get_document_outline",
        json!({"file_path":fixture.main.join("file.py"),"limit":1}),
    )
    .await
    .unwrap();
    let generation = &first["runtime_generation"];
    let continuation = json!({
        "file_path": fixture.main.join("file.py"), "limit": 1, "offset": first["next_offset"],
        "source_revision": first["source_revision"], "runtime_generation": generation,
    });
    let second = call(&client, "get_document_outline", continuation.clone())
        .await
        .unwrap();
    assert_eq!(second["symbols"][0]["name_path"], json!(["symbol1"]));
    error_code(
        call(
            &client,
            "get_document_outline",
            json!({"file_path":fixture.main.join("file.py"),"offset":1,"source_revision":first["source_revision"]}),
        )
        .await
        .unwrap_err(),
        "stale_continuation",
    );
    let profile = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(
        &fixture.profile,
        format!("{profile}\n# changed service profile\n"),
    )
    .unwrap();
    error_code(
        call(&client, "get_document_outline", continuation)
            .await
            .unwrap_err(),
        "stale_continuation",
    );
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1,
        "stale pagination must not start a replacement"
    );
    let fresh = call(
        &client,
        "get_document_outline",
        json!({"file_path":fixture.main.join("file.py")}),
    )
    .await
    .unwrap();
    assert_ne!(&fresh["runtime_generation"], generation);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Preflight rejects a late invalid path or an invalid shared option before demand.
#[tokio::test]
async fn outline_batch_preflight_rejects_before_start() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let file = fixture.main.join("file.py");
    for args in [
        json!({"file_path":file,"file_paths":[file]}),
        json!({"file_paths":[file],"offset":1}),
        json!({"file_paths":[file],"source_revision":null}),
        json!({"file_paths":[file],"runtime_generation":null}),
        json!({"file_paths":[file],"limit":201}),
        json!({"file_paths":[file],"kind_filter":"invalid-kind"}),
        json!({"file_paths":[file],"query":"é".repeat(501)}),
    ] {
        assert!(call(&client, "get_document_outline", args).await.is_err());
    }
    for (other, code) in [
        (fixture.linked.join("file.py"), "batch_workspace_conflict"),
        (
            fixture.main.with_file_name("denied.py"),
            "workspace_not_approved",
        ),
    ] {
        error_code(
            call(
                &client,
                "get_document_outline",
                json!({"file_paths":[file,other]}),
            )
            .await
            .unwrap_err(),
            code,
        );
    }
    assert_eq!(fixture.events(), [] as [Value; 0]);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A budget-shortened complete read can page into its original source revision.
#[tokio::test]
async fn outline_batch_fits_prefixes_and_continues() {
    let fixture = Fixture::new(4);
    let file = fixture.main.join("file.py");
    let huge = fixture.main.join("huge.py");
    let missing = fixture.main.join("missing.py");
    std::fs::write(&huge, "x = 0\n").unwrap();
    let names = (0..3)
        .map(|index| format!("{index}{}", "Ω\"\\".repeat(8000)))
        .collect::<Vec<_>>();
    let uri = |path| url::Url::from_file_path(path).unwrap().to_string();
    std::fs::write(
        fixture.main.join(".outlines.json"),
        serde_json::to_vec(&json!({
            (uri(&file)): names,
            (uri(&huge)): ["Ω".repeat(70_000),"after oversized symbol"],
        }))
        .unwrap(),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let full = call(&client, "get_document_outline", json!({"file_path":file}))
        .await
        .unwrap();
    assert_eq!(full["truncated"], false);
    assert!(full.get("source_revision").is_none());
    let paths = json!([file, huge, file, missing]);
    let result = call(&client, "get_document_outline", json!({"file_paths":paths}))
        .await
        .unwrap();
    assert!(serde_json::to_vec(&result).unwrap().len() <= 128 * 1024);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["results"].as_array().unwrap().len(), 4);
    for (index, item) in result["results"].as_array().unwrap().iter().enumerate() {
        assert_eq!(item["input_index"], index);
        assert_eq!(item["file_path"], paths[index]);
    }
    for index in [0, 2] {
        let outline = &result["results"][index]["outline"];
        assert_eq!(outline["symbols"], json!([full["symbols"][0]]));
        assert_eq!(outline["next_offset"], 1);
        assert_eq!(outline["truncated"], true);
        assert_eq!(outline["runtime_generation"], full["runtime_generation"]);
        let continuation = call(
            &client,
            "get_document_outline",
            json!({"file_path":file,"offset":outline["next_offset"],
                "source_revision":outline["source_revision"],
                "runtime_generation":outline["runtime_generation"]}),
        )
        .await
        .unwrap();
        assert_eq!(
            continuation["symbols"].as_array().unwrap(),
            &full["symbols"].as_array().unwrap()[1..]
        );
    }
    let oversized = &result["results"][1]["outline"];
    assert_eq!(oversized["symbols"], json!([]));
    assert_eq!(oversized["next_offset"], 0);
    assert!(oversized["source_revision"].is_string());
    assert_eq!(result["results"][3]["status"], "error");
    assert!(result["results"][3]["code"].is_i64());
    assert!(result["results"][3]["message"].is_string());
    assert!(result["results"][3]["retryable"].is_boolean());
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Outline protection must detect edits that keep the exact settled mtime and size.
#[tokio::test]
async fn outline_continuation_rejects_same_size_edit_with_preserved_mtime() {
    let fixture = Fixture::new(4);
    let file_path = fixture.main.join("file.py");
    let modified = std::time::SystemTime::now() - Duration::from_secs(10);
    let set_modified = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    };
    set_modified();
    let metadata = std::fs::metadata(&file_path).unwrap();

    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let first_args = json!({"file_path": file_path, "kind_filter": "function", "limit": 1});
    let first = call(&client, "get_document_outline", first_args.clone())
        .await
        .unwrap();
    assert!(first["truncated"].as_bool().unwrap());
    assert!(first["source_revision"].is_string());
    let mut continuation = first_args.clone();
    continuation["offset"] = first["next_offset"].clone();
    continuation["runtime_generation"] = first["runtime_generation"].clone();
    let assert_stale = |error| {
        let rmcp::ServiceError::McpError(error) = error else {
            panic!("expected stale outline continuation, got {error:?}");
        };
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(error.data.unwrap()["code"], "stale_continuation");
        assert!(error.message.contains("offset zero"));
    };
    assert_stale(
        call(&client, "get_document_outline", continuation.clone())
            .await
            .unwrap_err(),
    );

    continuation["source_revision"] = first["source_revision"].clone();
    let second = call(&client, "get_document_outline", continuation.clone())
        .await
        .unwrap();
    assert_eq!(second["symbols"][0]["name_path"], json!(["symbol1"]));
    assert_eq!(second["source_revision"], first["source_revision"]);
    continuation["offset"] = second["next_offset"].clone();
    continuation["source_revision"] = second["source_revision"].clone();
    let last = call(&client, "get_document_outline", continuation.clone())
        .await
        .unwrap();
    assert_eq!(last["symbols"][0]["name_path"], json!(["symbol2"]));
    assert_eq!(last["truncated"], false);

    std::fs::write(&file_path, "x = 2\n").unwrap();
    set_modified();
    let changed = std::fs::metadata(&file_path).unwrap();
    assert_eq!(changed.len(), metadata.len());
    assert_eq!(changed.modified().unwrap(), metadata.modified().unwrap());
    assert_stale(
        call(&client, "get_document_outline", continuation)
            .await
            .unwrap_err(),
    );

    let fresh = call(&client, "get_document_outline", first_args)
        .await
        .unwrap();
    assert_eq!(fresh["runtime_generation"], first["runtime_generation"]);
    assert_eq!(fresh["symbols"], first["symbols"]);
    assert_ne!(fresh["source_revision"], first["source_revision"]);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A live diagnostic subscription prevents capacity eviction and releases its pin after unsubscribe.
#[tokio::test]
#[expect(
    deprecated,
    reason = "exercises the supported legacy resource subscription protocol"
)]
async fn diagnostic_subscription_pins_only_its_runtime() {
    let fixture = Fixture::new(1);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let uri = crate::bridge::resources::make_uri(&fixture.main.join("file.py")).unwrap();
    client
        .peer()
        .subscribe(rmcp::model::SubscribeRequestParams::new(uri.clone()))
        .await
        .unwrap();
    error_code(
        call(&client, "get_hover", hover(&fixture.linked))
            .await
            .unwrap_err(),
        "workspace_capacity",
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["subscriptions"], 1);
    client
        .peer()
        .unsubscribe(rmcp::model::UnsubscribeRequestParams::new(uri))
        .await
        .unwrap();
    let value = call(&client, "get_hover", hover(&fixture.linked))
        .await
        .unwrap();
    assert!(value.to_string().contains("AUTHORED LINKED"));
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Profile invalidation cancels a response held by the old child and starts a fresh generation after cleanup.
#[tokio::test]
async fn profile_change_rejects_a_pending_old_result() {
    let fixture = Fixture::new(1);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    std::fs::write(fixture.main.join(".hold-response"), "").unwrap();
    let peer = client.peer().clone();
    let args = hover(&fixture.main);
    let pending = tokio::spawn(async move {
        peer.call_tool(
            CallToolRequestParams::new("get_hover")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
    });
    fixture.wait_event("hover", 2).await;
    let profile = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(&fixture.profile, format!("{profile}\n# reload\n")).unwrap();
    let peer = client.peer().clone();
    let args = hover(&fixture.main);
    let replacement = tokio::spawn(async move {
        peer.call_tool(
            CallToolRequestParams::new("get_hover")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
    });
    let old = tokio::time::timeout(Duration::from_secs(15), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    error_code(old, "workspace_invalidated");
    std::fs::remove_file(fixture.main.join(".hold-response")).unwrap();
    let value = tokio::time::timeout(Duration::from_secs(15), replacement)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        serde_json::to_value(value)
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        2
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Two independently initialized HTTP sessions share the same resident language-server process.
#[cfg(feature = "transport-http")]
#[tokio::test]
async fn http_sessions_share_one_worktree_backend() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let server = fixture.server(dispatcher.clone());
    let task = tokio::spawn(crate::transport::run_http(
        server,
        crate::HttpConfig::new(address),
        crate::transport::ShutdownSignal::new(),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if tokio::net::TcpStream::connect(address).await.is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let url = format!("http://{address}/mcp");
    let first = ()
        .serve(rmcp::transport::StreamableHttpClientTransport::from_uri(
            url.clone(),
        ))
        .await
        .unwrap();
    let second = ()
        .serve(rmcp::transport::StreamableHttpClientTransport::from_uri(
            url,
        ))
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        call(&first, "get_hover", hover(&fixture.main)),
        call(&second, "get_hover", hover(&fixture.main))
    );
    for value in [a.unwrap(), b.unwrap()] {
        assert!(value.to_string().contains("AUTHORED MAIN"));
    }
    let a = call(
        &first,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    let b = call(
        &second,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    let pid = &a["workspaces"][0]["servers"][0]["pid"];
    assert!(pid.as_u64().is_some_and(|pid| pid > 0));
    assert_eq!(pid, &b["workspaces"][0]["servers"][0]["pid"]);
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    first.cancel().await.unwrap();
    second.cancel().await.unwrap();
    task.abort();
    let _ = task.await;
    dispatcher.shutdown().await;
}

/// Canonical aliases select the same runtime and initialize with its selected roots.
#[tokio::test]
async fn canonical_alias_and_selected_initialize_root() {
    let fixture = Fixture::new(4);
    let alias = fixture.main.with_file_name("alias");
    std::os::unix::fs::symlink(&fixture.main, &alias).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let response = call(&client, "get_hover", hover(&alias)).await.unwrap();
    assert!(response.to_string().contains("AUTHORED MAIN"));
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    let events = fixture.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    let initialize = events
        .iter()
        .find(|event| event["event"] == "initialize")
        .unwrap();
    let expected = url::Url::from_directory_path(&fixture.main)
        .unwrap()
        .to_string();
    assert_eq!(
        initialize["params"]["rootUri"]
            .as_str()
            .unwrap()
            .trim_end_matches('/'),
        expected.trim_end_matches('/')
    );
    assert_eq!(
        initialize["params"]["workspaceFolders"][0]["uri"],
        initialize["params"]["rootUri"]
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A diagnostics-only backend cannot prevent a separately routed hover backend.
#[tokio::test]
async fn unrelated_backend_failure_does_not_block_hover() {
    let fixture = Fixture::new(4);
    let working = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(&fixture.profile, format!("[[lsp_servers]]\nname='diagnostics_backend'\nlanguage_id='python'\ncommand='/missing/diagnostics-backend'\nhandles=['diagnostics']\nfile_patterns=['*.py']\n{working}handles=['hover']\nname='hover_backend'\n")).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    let servers = status["workspaces"][0]["servers"].as_array().unwrap();
    assert_eq!(
        servers
            .iter()
            .find(|server| server["server"] == "diagnostics_backend")
            .unwrap()["state"],
        "not_started"
    );
    assert_eq!(
        servers
            .iter()
            .find(|server| server["server"] == "hover_backend")
            .unwrap()["state"],
        "ready"
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Status observes a confirmed child exit without starting a retry or retaining its PID.
#[tokio::test]
async fn status_reports_reaped_child_failure_once() {
    let mut fixture = Fixture::new(4);
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .idle_timeout_seconds = std::num::NonZeroU64::new(60).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    let pid = fixture
        .events()
        .iter()
        .find(|event| event["event"] == "start")
        .unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            if status.as_ref().map_or(true, |status| {
                status.rsplit_once(") ").unwrap().1.starts_with('Z')
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for _ in 0..3 {
        let status = call(
            &client,
            "get_workspace_status",
            json!({"workspace_path":fixture.main}),
        )
        .await
        .unwrap();
        let server = &status["workspaces"][0]["servers"][0];
        assert_eq!(server["state"], "failed");
        assert!(server["pid"].is_null());
        assert_eq!(server["start_failures"], 1);
        assert!(server["last_error"].is_string());
        assert!(server["retry_after_ms"].as_u64().unwrap() <= 5000);
    }
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Empty Git markers remain non-Git, while malformed metadata remains a boundary.
#[test]
fn explicit_non_git_empty_marker_and_malformed_boundary() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join(".git");
    std::fs::create_dir(&marker).unwrap();
    assert!(
        super::discovery::inspect(root.path(), true)
            .unwrap()
            .1
            .is_none()
    );
    std::fs::write(marker.join("HEAD"), "malformed").unwrap();
    assert!(super::discovery::inspect(root.path(), true).is_err());
}

/// Every mode/profile keeps its public catalog within the existing byte budget.
#[tokio::test]
async fn dispatcher_catalog_budget_and_static_null_support() {
    for profile in [
        crate::config::ToolProfile::Agent,
        crate::config::ToolProfile::Full,
    ] {
        let mut fixture = Fixture::new(4);
        fixture.config.mcp.tool_profile = profile;
        let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
        let (client, task) = connect(fixture.server(dispatcher.clone())).await;
        assert_eq!(
            call(&client, "get_tool_support", json!({})).await.unwrap(),
            call(&client, "get_tool_support", json!({"file_path":null}))
                .await
                .unwrap()
        );
        let tools = client.peer().list_all_tools().await.unwrap();
        let expected = if profile == crate::config::ToolProfile::Full {
            42
        } else {
            39
        };
        assert_eq!(tools.len(), expected);
        let size = serde_json::to_vec(&tools).unwrap().len();
        assert!(
            size <= TOOLS_LIST_TOTAL_BUDGET_BYTES,
            "dispatcher catalog uses {size} bytes"
        );
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();

        let (client, task) = connect(fixture.static_server()).await;
        let omitted = call(&client, "get_tool_support", json!({})).await.unwrap();
        let explicit_null = call(&client, "get_tool_support", json!({"file_path":null}))
            .await
            .unwrap();
        assert_eq!(omitted, explicit_null);
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}

/// A ready peer keeps answering while an idle provider awaits a file request.
#[tokio::test]
async fn workspace_symbol_search_distinguishes_idle_and_initializing_peers() {
    let mut fixture = Fixture::new(4);
    fixture.config.mcp.tool_prefix = Some("test".parse().unwrap());
    fixture.configure_workspace_symbols();
    let ts_file = fixture.main.join("file.ts");
    let gate = fixture.main.join(".hold-start-file.ts");
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let (second, second_task) = connect(fixture.server(dispatcher.clone())).await;
    let status = || {
        call(
            &client,
            "test_get_workspace_status",
            json!({"workspace_path":fixture.main}),
        )
    };
    let search = || {
        call(
            &client,
            "test_workspace_symbol_search",
            json!({"query":"file", "workspace_path":fixture.main}),
        )
    };
    let assert_ts_state = |status: &Value, state: &str| {
        let servers = &status["workspaces"][0]["servers"];
        assert_eq!(servers[0]["server"], "typescript", "{status}");
        assert_eq!(servers[0]["state"], state, "{status}");
        assert_eq!(servers[1]["state"], "ready", "{status}");
    };
    let assert_partial = |result: &Value, outcome: &str| {
        let symbols = result["symbols"].as_array().unwrap();
        assert_eq!(symbols.len(), 1, "{result}");
        assert_eq!(symbols[0]["server"], "python", "{result}");
        assert_eq!(symbols[0]["name"], "file.py", "{result}");
        assert_eq!(result["servers"][0]["server"], "typescript", "{result}");
        assert_eq!(result["servers"][0]["outcome"], outcome, "{result}");
        assert_eq!(result["servers"][1]["outcome"], "answered", "{result}");
    };

    call(&client, "test_get_hover", hover(&fixture.main))
        .await
        .unwrap();
    assert_ts_state(&status().await.unwrap(), "not_started");
    for _ in 0..2 {
        let result = search().await.unwrap();
        assert_partial(&result, "not_started");
        let guidance = &result["servers"][0]["guidance"];
        assert_eq!(guidance["reason"], "not_started", "{result}");
        let action = guidance["next_action"].as_str().unwrap();
        assert!(action.contains("file-scoped") && action.contains("absolute path"));
        assert_ts_state(&status().await.unwrap(), "not_started");
    }

    std::fs::write(&gate, "").unwrap();
    let demand = tokio::spawn(async move {
        let result = call(
            &second,
            "test_get_hover",
            json!({"file_path":ts_file,"line":1,"character":7}),
        )
        .await;
        (second, result)
    });
    fixture.wait_event("initialize", 2).await;
    assert_ts_state(&status().await.unwrap(), "starting");
    let result = search().await.unwrap();
    assert_partial(&result, "initializing");
    let guidance = &result["servers"][0]["guidance"];
    assert_eq!(guidance["reason"], "initializing", "{result}");
    assert!(guidance["next_action"].as_str().unwrap().contains("Retry"));
    std::fs::remove_file(gate).unwrap();
    let (second, response) = demand.await.unwrap();
    response.unwrap();
    assert_ts_state(&status().await.unwrap(), "ready");

    let result = search().await.unwrap();
    let symbols = result["symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 2, "{result}");
    assert_eq!(symbols[0]["server"], "typescript", "{result}");
    assert_eq!(symbols[0]["name"], "file.ts", "{result}");
    assert_eq!(symbols[1]["server"], "python", "{result}");
    assert_eq!(result["servers"][0]["outcome"], "answered", "{result}");
    assert!(result["servers"][0].get("guidance").is_none(), "{result}");
    dispatcher.shutdown().await;
    second.cancel().await.unwrap();
    client.cancel().await.unwrap();
    second_task.await.unwrap();
    task.await.unwrap();
}

/// A live peer without workspace-symbol capability does not satisfy demand.
#[tokio::test]
async fn workspace_symbol_search_starts_preferred_provider_without_capable_peer() {
    let fixture = Fixture::new(4);
    fixture.configure_workspace_symbols();
    std::fs::write(fixture.main.join(".disable-symbols-file.py"), "").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    let result = call(
        &client,
        "workspace_symbol_search",
        json!({"query":"file", "workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    assert_eq!(result["symbols"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["symbols"][0]["server"], "typescript", "{result}");
    assert_eq!(result["servers"][0]["outcome"], "answered", "{result}");
    assert_eq!(
        result["servers"][1]["outcome"], "capability_not_advertised",
        "{result}"
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Workspace pulls reach only the named provider and return only authorized files.
#[tokio::test]
async fn workspace_diagnostics_selects_one_provider_and_filters_its_report() {
    let fixture = Fixture::new(4);
    let profile = std::fs::read_to_string(&fixture.profile).unwrap();
    let unrelated = profile.replace("language_id='python'", "language_id='rust'");
    let selected = profile.replace(
        "language_id='python'",
        "name='ty-fixture'\nlanguage_id='python'",
    );
    std::fs::write(&fixture.profile, format!("{unrelated}\n{selected}")).unwrap();
    let allowed = fixture.main.join("file.py");
    let foreign = fixture.linked.join("file.py");
    let escape = fixture.main.join("escape.py");
    std::os::unix::fs::symlink(&foreign, &escape).unwrap();
    let uri = |path: &Path| crate::bridge::path_to_uri(path).unwrap();
    let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
    let diagnostic = |message: &str| json!({"range":range,"message":message,"code":11});
    let mut allowed_diagnostic = diagnostic("in scope");
    allowed_diagnostic["relatedInformation"] = json!([{
        "location":{"uri":uri(&foreign),"range":range},"message":"foreign related text"
    }]);
    let item = |uri: lsp_types::Uri, diagnostics: Value| json!({"uri":uri,"version":null,"kind":"full","items":diagnostics});
    let report = json!({"items":[
        item(uri(&allowed), json!([allowed_diagnostic])),
        item(uri(&foreign), json!([diagnostic("foreign diagnostic")])),
        item(uri(&escape), json!([diagnostic("escaped diagnostic")])),
        item(lsp_types::Uri::from("untitled:foreign".to_owned()), json!([diagnostic("virtual diagnostic")])),
    ]});
    let report_path = fixture.main.join(".workspace-diagnostics.json");
    std::fs::write(&report_path, report.to_string()).unwrap();

    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let tool = "get_workspace_diagnostics";
    let unauthorized = tempfile::tempdir().unwrap();
    assert!(
        call(
            &client,
            tool,
            json!({"server":"ty-fixture","workspace_path":unauthorized.path()}),
        )
        .await
        .is_err()
    );
    assert_eq!(fixture.events(), [] as [Value; 0]);

    let args = json!({"server":"ty-fixture","workspace_path":fixture.main});
    let result = call(&client, tool, args.clone()).await.unwrap();
    assert_eq!(
        result,
        json!({
            "server":"ty-fixture", "status":"complete","truncated":false,
            "position_encoding":"utf-8",
            "diagnostics":[{"file_path":allowed,"message":"in scope","range":range,"code":11,
                "navigation_position":{"line":1,"character":1}}]
        })
    );
    let events = fixture.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "initialize")
            .count(),
        1
    );
    let requests: Vec<_> = events
        .iter()
        .filter(|event| event["method"] == "workspace/diagnostic")
        .collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["params"],
        json!({"identifier":"fixture","previousResultIds":[]})
    );
    assert!(
        events
            .iter()
            .all(|event| event["method"] != "textDocument/didOpen")
    );

    for diagnostics in [
        vec![diagnostic("small"); 257],
        vec![diagnostic(&"🦀".repeat(32_768)), diagnostic("small")],
    ] {
        let report = json!({"items":[item(uri(&allowed), json!(diagnostics))]});
        std::fs::write(&report_path, report.to_string()).unwrap();
        let result = call(&client, tool, args.clone()).await.unwrap();
        assert_eq!(result["status"], "partial");
        assert_eq!(result["truncated"], true);
        let retained = result["diagnostics"].as_array().unwrap();
        assert_eq!(
            retained.len(),
            if diagnostics.len() > 256 { 256 } else { 1 }
        );
        assert!(retained.iter().all(|d| d["message"] == "small"));
        assert!(result.to_string().len() <= 131_072);
    }

    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// The returned UTF-16 start navigates to the original UTF-8 provider column.
#[tokio::test]
async fn workspace_diagnostic_start_can_be_copied_into_hover() {
    let fixture = Fixture::new(4);
    let path = fixture.main.join("file.py");
    std::fs::write(&path, "\"\"\"\né😀 token\n\"\"\"\n").unwrap();
    let diagnostic = |character, message| {
        json!({
            "range":{"start":{"line":1,"character":character},"end":{"line":1,"character":character}},
            "message":message
        })
    };
    let report = json!({"items":[{
        "uri":crate::bridge::path_to_uri(&path).unwrap(),
        "version":null,"kind":"full",
        "items":[diagnostic(1, "inside a character"), diagnostic(20, "past line end"), diagnostic(7, "token")]
    }]});
    std::fs::write(
        fixture.main.join(".workspace-diagnostics.json"),
        report.to_string(),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let result = call(
        &client,
        "get_workspace_diagnostics",
        json!({"server":"python","workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "complete");
    assert_eq!(result["position_encoding"], "utf-8");
    let diagnostics = result["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 3);
    for (actual, raw) in diagnostics
        .iter()
        .zip(report["items"][0]["items"].as_array().unwrap())
    {
        assert_eq!(actual["range"], raw["range"]);
        assert_eq!(actual["message"], raw["message"]);
    }
    assert!(diagnostics[0].get("navigation_position").is_none());
    assert!(diagnostics[1].get("navigation_position").is_none());
    let finding = &diagnostics[2];
    let position = &finding["navigation_position"];
    assert_eq!(position, &json!({"line":2,"character":5}));
    assert!(
        fixture
            .events()
            .iter()
            .all(|event| event["method"] != "textDocument/didOpen")
    );

    call(
        &client,
        "get_hover",
        json!({"file_path":finding["file_path"],"line":position["line"],"character":position["character"]}),
    )
    .await
    .unwrap();
    let events = fixture.events();
    let hover = events
        .iter()
        .find(|event| event["method"] == "textDocument/hover")
        .unwrap();
    assert_eq!(hover["params"]["position"], json!({"line":1,"character":7}));

    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Effective marker filtering and settled fallback apply to lazy demand too.
#[tokio::test]
async fn demand_uses_marker_filtered_and_settled_routes() {
    let fixture = Fixture::new(4);
    let working = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(&fixture.profile, format!("{working}\n{working}name='absent'\n[lsp_servers.heuristics]\nproject_markers=['ABSENT-MARKER']\n")).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let support = call(&client, "get_tool_support", json!({})).await.unwrap();
    assert_eq!(support["basis"], "configured");
    assert_eq!(fixture.events().len(), 0);
    assert!(
        support["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "get_hover" && tool["coverage"] == "unknown")
    );
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();

    std::fs::write(&fixture.profile, format!("{working}\n[[lsp_servers]]\nname='failed_hover'\nlanguage_id='python'\ncommand='/missing/hover-provider'\nhandles=['hover']\nfile_patterns=['*.py']\n")).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(
        &client,
        "get_tool_support",
        json!({"file_path":fixture.main.join("file.py")}),
    )
    .await
    .unwrap_err();
    // The support call settled the explicit failure and started the healthy catch-all.
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Null optional items leave emitted targets usable through public dispatcher calls.
#[tokio::test]
async fn portable_call_targets_treat_null_item_as_absent() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let outline = call(
        &client,
        "get_document_outline",
        json!({"file_path":fixture.main.join("file.py"),"include_targets":true}),
    )
    .await
    .unwrap();
    let target = &outline["symbols"][0]["symbol_target"];
    assert!(target.is_object(), "{outline}");
    for (tool, field) in [("get_incoming_calls", "from"), ("get_outgoing_calls", "to")] {
        let direct = call(&client, tool, json!({"symbol_target":target,"item":null}))
            .await
            .unwrap();
        assert_eq!(direct["status"], "ok", "{tool}: {direct}");
        let item = &direct["calls"][0][field];
        assert_eq!(item["name"], "entry", "{direct}");
        assert_eq!(item["data"]["marker"], "AUTHORED MAIN", "{direct}");
        assert!(item["dispatcher_context"].is_string(), "{direct}");
        let mixed = call(&client, tool, json!({"symbol_target":target,"item":item})).await;
        assert!(mixed.is_err(), "non-null mixed item must reject: {mixed:?}");
        let followed = call(&client, tool, json!({"item":item})).await.unwrap();
        assert_eq!(followed["calls"][0][field]["data"], item["data"]);
    }
    let preparations: Vec<_> = fixture
        .events()
        .into_iter()
        .filter(|event| event["method"] == "textDocument/prepareCallHierarchy")
        .collect();
    assert_eq!(preparations.len(), 2, "one direct preparation per consumer");
    for request in preparations {
        assert_eq!(
            request["params"]["position"],
            json!({"line":0,"character":0})
        );
    }
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Only the producing backend's restart invalidates a hierarchy continuation.
#[tokio::test]
async fn hierarchy_context_survives_unrelated_backend_start_and_restart() {
    let fixture = Fixture::new(4);
    let working = std::fs::read_to_string(&fixture.profile).unwrap();
    let go = working
        .replace("language_id='python'", "language_id='go'")
        .replace("*.py", "*.go");
    std::fs::write(&fixture.profile, format!("{working}\n{go}")).unwrap();
    std::fs::write(fixture.main.join("other.go"), "package main\n").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let initial = call(&client, "get_incoming_calls", hover(&fixture.main))
        .await
        .unwrap();
    let item = initial["calls"][0]["from"].clone();
    assert!(item["dispatcher_context"].is_string());
    call(&client, "get_incoming_calls", json!({"item":item}))
        .await
        .unwrap();
    call(
        &client,
        "get_hover",
        json!({"file_path":fixture.main.join("other.go"),"line":1,"character":1}),
    )
    .await
    .unwrap();
    call(&client, "get_incoming_calls", json!({"item":item}))
        .await
        .unwrap();
    call(
        &client,
        "restart_server",
        json!({"workspace_path":fixture.main,"servers":["go"]}),
    )
    .await
    .unwrap();
    call(&client, "get_incoming_calls", json!({"item":item}))
        .await
        .unwrap();
    let mut tampered = item.clone();
    tampered["name"] = json!("forged");
    error_code(
        call(&client, "get_incoming_calls", json!({"item":tampered}))
            .await
            .unwrap_err(),
        "stale_continuation",
    );
    call(
        &client,
        "restart_server",
        json!({"workspace_path":fixture.main,"servers":["python"]}),
    )
    .await
    .unwrap();
    error_code(
        call(&client, "get_incoming_calls", json!({"item":item}))
            .await
            .unwrap_err(),
        "stale_continuation",
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Targeted restart and local cache/log reads never demand an unused missing backend.
#[tokio::test]
async fn targeted_restart_preserves_unrelated_lazy_backend() {
    let fixture = Fixture::new(4);
    let working = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(&fixture.profile,format!("{working}\n[[lsp_servers]]\nlanguage_id='go'\ncommand='/missing/go'\nfile_patterns=['*.go']\n")).unwrap();
    std::fs::write(fixture.main.join("other.go"), "package main\n").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    call(
        &client,
        "restart_server",
        json!({"workspace_path":fixture.main,"servers":["python"]}),
    )
    .await
    .unwrap();
    call(
        &client,
        "get_server_logs",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    call(
        &client,
        "get_server_messages",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    let _ = call(
        &client,
        "get_cached_diagnostics",
        json!({"file_path":fixture.main.join("other.go")}),
    )
    .await;
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    let go = status["workspaces"][0]["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|server| server["server"] == "go")
        .unwrap();
    assert_eq!(go["state"], "not_started");
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A corrupt nested repository cannot borrow its approved parent's Git authority.
#[tokio::test]
async fn corrupt_nested_git_does_not_fall_back_to_approved_parent() {
    let fixture = Fixture::new(4);
    let nested = fixture.main.join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg(&nested)
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(nested.join("file.py"), "x=2\n").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    error_code(
        call(&client, "get_hover", hover(&nested))
            .await
            .unwrap_err(),
        "workspace_not_approved",
    );
    std::fs::rename(nested.join(".git/HEAD"), nested.join(".git/HEAD.saved")).unwrap();
    error_code(
        call(&client, "get_hover", hover(&nested))
            .await
            .unwrap_err(),
        "workspace_not_approved",
    );
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A nested peer stays replayable through the issuing provider, while portable
/// navigation uses the dispatcher selection for the peer's file.
#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn call_targets_stay_in_the_issuing_workspace(#[case] approved: bool) {
    let mut fixture = Fixture::new(4);
    let nested = fixture.main.join("nested workspace");
    std::fs::create_dir(&nested).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg(&nested)
            .status()
            .unwrap()
            .success()
    );
    let peer = nested.join("file.py");
    std::fs::write(&peer, "x = 2\n").unwrap();
    std::fs::write(nested.join("marker"), "NESTED").unwrap();
    std::fs::write(fixture.main.join(".call-peer"), "nested workspace/file.py").unwrap();
    if approved {
        fixture
            .config
            .dispatcher
            .as_mut()
            .unwrap()
            .repositories
            .push(crate::config::DispatcherEntry {
                path: nested.clone(),
                profile: fixture.profile.clone(),
            });
    }
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    for (tool, field) in [("get_incoming_calls", "from"), ("get_outgoing_calls", "to")] {
        let mut query = hover(&fixture.main);
        query["include_targets"] = json!(true);
        let initial = call(&client, tool, query).await.unwrap();
        let retained = &initial["calls"][0];
        assert_eq!(initial["status"], "ok", "{initial}");
        assert_eq!(
            retained[field]["uri"],
            crate::bridge::path_to_uri(&peer).unwrap().as_ref()
        );
        assert_eq!(retained[field]["data"]["marker"], "AUTHORED MAIN");
        assert!(retained[field]["dispatcher_context"].is_string());
        assert!(retained.get("symbol_target").is_none(), "{retained}");
        assert_eq!(
            retained["symbol_target_unavailable"]["reason"],
            "workspace_unverifiable"
        );
        let continued = call(
            &client,
            tool,
            json!({"item": retained[field], "include_targets": true}),
        )
        .await
        .unwrap();
        let replayed = &continued["calls"][0];
        assert_eq!(replayed[field]["data"], retained[field]["data"]);
        assert_eq!(replayed["from_ranges"], retained["from_ranges"]);
        assert_eq!(
            replayed["symbol_target_unavailable"],
            retained["symbol_target_unavailable"]
        );
        assert!(continued.get("status").is_none(), "{continued}");
    }
    assert!(
        fixture
            .events()
            .iter()
            .all(|event| event["cwd"] != json!(nested)),
        "checking a target must not start the peer runtime"
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Inline and deferred inlay locations only name files owned by the issuing
/// workspace, even when a nested workspace contains valid source.
#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn inlay_targets_stay_in_the_issuing_workspace(#[case] approved: bool) {
    let mut fixture = Fixture::new(4);
    let file = fixture.main.join("file.py");
    let nested = fixture.main.join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg(&nested)
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(nested.join("file.py"), "x = 2\n").unwrap();
    std::fs::write(fixture.main.join(".inlay-peer"), "nested/file.py").unwrap();
    if approved {
        fixture
            .config
            .dispatcher
            .as_mut()
            .unwrap()
            .repositories
            .push(crate::config::DispatcherEntry {
                path: nested.clone(),
                profile: fixture.profile.clone(),
            });
    }
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let listed = call(
        &client,
        "get_inlay_hints",
        json!({
            "file_path":file, "start_line":1,"start_character":1,
            "end_line":1,"end_character":5,"include_targets":true
        }),
    )
    .await
    .unwrap();
    let hint = &listed["hints"][0];
    let expected = json!([
        {"value":"local","location":{"file_path":file,"line":1,"character":1}},
        {"value":": "},
        {"value":"nested"}
    ]);
    assert_eq!(hint["label"], "local: nested");
    assert_eq!(hint["label_parts"], expected);
    let resolved = call(
        &client,
        "resolve_inlay_hint",
        json!({"file_path":file,"hint_ref":hint["hint_ref"]}),
    )
    .await
    .unwrap();
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["hint"]["label"], "local: nested");
    assert_eq!(resolved["hint"]["label_parts"], expected);
    assert!(
        fixture
            .events()
            .iter()
            .all(|event| event["cwd"] != json!(nested)),
        "checking a target must not start the peer runtime"
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Diagnostic resources accept an approved root alias and release its subscription pin.
#[tokio::test]
#[expect(
    deprecated,
    reason = "exercises legacy stateful resource subscriptions"
)]
async fn diagnostic_resources_use_approved_canonical_alias() {
    let fixture = Fixture::new(1);
    let alias = fixture.main.parent().unwrap().join("alias");
    std::os::unix::fs::symlink(&fixture.main, &alias).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&alias)).await.unwrap();
    fixture.wait_event("request", 3).await;
    let uri = crate::bridge::resources::make_uri(&alias.join("file.py")).unwrap();
    let read = client
        .peer()
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.clone()))
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&read)
            .unwrap()
            .contains("AUTHORED MAIN")
    );
    client
        .peer()
        .subscribe(rmcp::model::SubscribeRequestParams::new(uri.clone()))
        .await
        .unwrap();
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":alias}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["subscriptions"], 1);
    client
        .peer()
        .unsubscribe(rmcp::model::UnsubscribeRequestParams::new(uri))
        .await
        .unwrap();
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":alias}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["subscriptions"], 0);
    assert!(
        call(&client, "get_hover", hover(&fixture.linked))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED LINKED")
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A failed provider with no healthy fallback is retried only on eligible demand.
#[tokio::test]
async fn lost_route_keeps_demand_only_backoff_and_recovery() {
    let fixture = Fixture::new(4);
    let failure = fixture.main.join(".fail-start");
    std::fs::write(&failure, "").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    error_code(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap_err(),
        "workspace_unavailable",
    );
    error_code(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap_err(),
        "workspace_unavailable",
    );
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["health"], "failed");
    assert_eq!(
        status["workspaces"][0]["diagnostic"]["code"],
        "language_server_start_failed"
    );
    assert_eq!(
        status["workspaces"][0]["servers"][0]["diagnostic"],
        status["workspaces"][0]["diagnostic"]
    );
    std::fs::remove_file(&failure).unwrap();
    let recovered = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match call(&client, "get_hover", hover(&fixture.main)).await {
                Ok(value) => break value,
                Err(rmcp::ServiceError::McpError(error)) => {
                    let data = error.data.unwrap();
                    assert_eq!(data["code"], "workspace_unavailable");
                    let retry = data["retry_after_ms"].as_u64().unwrap();
                    tokio::time::sleep(Duration::from_millis(retry.min(1000) + 1)).await;
                }
                Err(other) => panic!("unexpected recovery error: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(recovered.to_string().contains("AUTHORED MAIN"));
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["health"], "healthy");
    assert!(status["workspaces"][0]["diagnostic"].is_null());
    assert!(status["workspaces"][0]["servers"][0]["diagnostic"].is_null());
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        2
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Authentic opaque items stay on their producer after an explicit provider recovers.
#[tokio::test]
async fn hierarchy_followups_keep_producer_after_route_recovery() {
    let fixture = Fixture::new(4);
    let working = std::fs::read_to_string(&fixture.profile).unwrap();
    let other_events = fixture.main.parent().unwrap().join("explicit.jsonl");
    let explicit = working.replace(
        &format!("{:?}", fixture.events),
        &format!("{other_events:?}"),
    );
    std::fs::write(
        &fixture.profile,
        format!(
            "{working}\n{explicit}name='explicit'\nhandles=['call_hierarchy','type_hierarchy']\n"
        ),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    std::fs::write(fixture.main.join(".fail-start"), "").unwrap();
    error_code(
        call(&client, "get_incoming_calls", hover(&fixture.main))
            .await
            .unwrap_err(),
        "workspace_unavailable",
    );
    std::fs::remove_file(fixture.main.join(".fail-start")).unwrap();
    let mut items = Vec::new();
    for (method, field) in [
        ("get_incoming_calls", "from"),
        ("get_outgoing_calls", "to"),
        ("get_supertypes", ""),
        ("get_subtypes", ""),
    ] {
        let result = call(&client, method, hover(&fixture.main)).await.unwrap();
        let item = if field.is_empty() {
            result["items"][0].clone()
        } else {
            result["calls"][0][field].clone()
        };
        assert!(item["dispatcher_context"].is_string(), "{result}");
        items.push((method, item));
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while call(
            &client,
            "get_tool_support",
            json!({"file_path":fixture.main.join("file.py")}),
        )
        .await
        .is_err()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let before = std::fs::read_to_string(&other_events)
        .unwrap_or_default()
        .lines()
        .count();
    for (method, item) in &items {
        call(&client, method, json!({"item":item})).await.unwrap();
    }
    let methods = [
        "callHierarchy/incomingCalls",
        "callHierarchy/outgoingCalls",
        "typeHierarchy/supertypes",
        "typeHierarchy/subtypes",
    ];
    let events: Vec<Value> = std::fs::read_to_string(&other_events)
        .unwrap()
        .lines()
        .skip(before)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        !events
            .iter()
            .any(|event| methods.contains(&event["method"].as_str().unwrap_or_default())),
        "opaque item reached recovered provider: {events:?}"
    );
    call(
        &client,
        "restart_server",
        json!({"workspace_path":fixture.main,"servers":["python"]}),
    )
    .await
    .unwrap();
    for (method, item) in items {
        error_code(
            call(&client, method, json!({"item":item}))
                .await
                .unwrap_err(),
            "stale_continuation",
        );
    }
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

async fn wait_activity(client: &Client, active: usize, state: Option<&str>) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = call(client, "get_workspace_status", json!({}))
                .await
                .unwrap();
            let row = &status["workspaces"][0];
            if row["active_requests"] == active
                && state.is_none_or(|state| row["servers"][0]["state"] == state)
            {
                break row.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

/// Cold cancellation cannot add a pin; shared start and overlapping successful callers survive.
#[tokio::test]
#[expect(
    deprecated,
    reason = "covers stateful resources subscription cancellation"
)]
async fn cold_subscribe_cancellation_preserves_survivors_and_committed_pins() {
    for mode in 0..3 {
        let fixture = Fixture::new(4);
        std::fs::write(fixture.main.join(".hold-start"), "").unwrap();
        let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
        let (client, task) = connect(fixture.server(dispatcher.clone())).await;
        let uri = crate::bridge::resources::make_uri(&fixture.main.join("file.py")).unwrap();
        let request = || {
            serde_json::from_value(json!({"method":"resources/subscribe","params":{"uri":uri}}))
                .unwrap()
        };
        let first = client
            .peer()
            .send_cancellable_request(request(), rmcp::service::PeerRequestOptions::no_options())
            .await
            .unwrap();
        fixture.wait_event("initialize", 1).await;
        let second = if mode > 0 {
            Some(
                client
                    .peer()
                    .send_cancellable_request(
                        request(),
                        rmcp::service::PeerRequestOptions::no_options(),
                    )
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        if mode > 0 {
            wait_activity(&client, 2, Some("starting")).await;
        }
        first.cancel(None).await.unwrap();
        let second = if mode == 2 {
            second.unwrap().cancel(None).await.unwrap();
            None
        } else {
            second
        };
        let pending = usize::from(mode == 1);
        let held = wait_activity(&client, pending, Some("starting")).await;
        assert_eq!(held["subscriptions"], 0);
        std::fs::remove_file(fixture.main.join(".hold-start")).unwrap();
        if let Some(second) = second {
            second.await_response().await.unwrap();
        } else {
            call(&client, "get_hover", hover(&fixture.main))
                .await
                .unwrap();
        }
        let expected = usize::from(mode == 1);
        let settled = wait_activity(&client, 0, Some("ready")).await;
        assert_eq!(settled["subscriptions"], expected);
        if mode == 1 {
            let duplicate = client
                .peer()
                .send_cancellable_request(
                    request(),
                    rmcp::service::PeerRequestOptions::no_options(),
                )
                .await
                .unwrap();
            duplicate.cancel(None).await.unwrap();
            let status = call(&client, "get_workspace_status", json!({}))
                .await
                .unwrap();
            assert_eq!(status["workspaces"][0]["subscriptions"], 1);
            client
                .peer()
                .unsubscribe(rmcp::model::UnsubscribeRequestParams::new(uri))
                .await
                .unwrap();
            let status = call(&client, "get_workspace_status", json!({}))
                .await
                .unwrap();
            assert_eq!(status["workspaces"][0]["subscriptions"], 0);
        }
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}

fn automatic_fixture(fixture: &mut Fixture) -> PathBuf {
    let zone = fixture.main.parent().unwrap().join("automatic");
    std::fs::create_dir(&zone).unwrap();
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .auto_workspaces
        .push(crate::config::DispatcherEntry {
            path: zone.clone(),
            profile: fixture.profile.clone(),
        });
    zone
}

fn script_directory(path: &Path, marker: &str) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(path.join("file.py"), "x = 1\n").unwrap();
    std::fs::write(path.join("marker"), marker).unwrap();
}

/// Automatic status is transient, and markerless files start a shared backend despite heuristics.
#[tokio::test]
async fn automatic_markerless_demand_and_transient_status() {
    let mut fixture = Fixture::new(4);
    let zone = automatic_fixture(&mut fixture);
    let script = zone.join("script");
    script_directory(&script, "PLAIN SCRIPT");
    let profile = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(
        &fixture.profile,
        format!("{profile}\n[lsp_servers.heuristics]\nproject_markers=['pyproject.toml']\n"),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let reconciler = dispatcher.spawn_reconciler();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let (second, second_task) = connect(fixture.server(dispatcher.clone())).await;
    for index in 0..5 {
        let directory = zone.join(format!("status-{index}"));
        std::fs::create_dir(&directory).unwrap();
        let status = call(
            &client,
            "get_workspace_status",
            json!({"workspace_path": directory}),
        )
        .await
        .unwrap();
        assert_eq!(status["workspaces"][0]["temporary"], true);
        assert_eq!(status["workspaces"][0]["state"], "discovered");
    }
    let status = call(&client, "get_workspace_status", json!({}))
        .await
        .unwrap();
    assert!(
        status["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["temporary"] == false)
    );
    assert_eq!(fixture.events().len(), 0);
    let (first, other) = tokio::join!(
        call(&client, "get_hover", hover(&script)),
        call(&second, "get_hover", hover(&script))
    );
    assert!(first.unwrap().to_string().contains("PLAIN SCRIPT"));
    assert!(other.unwrap().to_string().contains("PLAIN SCRIPT"));
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "initialize")
            .count(),
        1
    );
    let outline = call(
        &client,
        "get_document_outline",
        json!({"file_path":script.join("file.py"),"limit":1}),
    )
    .await
    .unwrap();
    let generation = outline["runtime_generation"].clone();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = call(&client, "get_workspace_status", json!({}))
                .await
                .unwrap();
            if status["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["temporary"] == false)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        call(&client, "get_hover", hover(&script))
            .await
            .unwrap()
            .to_string()
            .contains("PLAIN SCRIPT")
    );
    error_code(call(&client, "get_document_outline", json!({"file_path":script.join("file.py"),"limit":1,"offset":1,"runtime_generation":generation,"source_revision":outline["source_revision"]})).await.unwrap_err(), "stale_continuation");
    dispatcher.shutdown().await;
    reconciler.await.unwrap();
    client.cancel().await.unwrap();
    second.cancel().await.unwrap();
    task.await.unwrap();
    second_task.await.unwrap();
}

/// Only ancestors contribute markers; overlapping parents select their most specific profile.
#[tokio::test]
async fn automatic_ancestor_roots_and_policy_priority() {
    let mut fixture = Fixture::new(4);
    let zone = automatic_fixture(&mut fixture);
    let root = zone.join("project");
    let nested = root.join("nested");
    script_directory(&root, "PROJECT ROOT");
    script_directory(&nested, "NESTED ROOT");
    std::fs::write(
        root.join("pyproject.toml"),
        "invalid manifest is still a marker",
    )
    .unwrap();
    let profile = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(
        &fixture.profile,
        format!("{profile}\n[lsp_servers.heuristics]\nproject_markers=['pyproject.toml']\n"),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    assert!(
        call(&client, "get_hover", hover(&nested))
            .await
            .unwrap()
            .to_string()
            .contains("PROJECT ROOT")
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":nested}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["workspace_path"], json!(root));
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();

    // A sibling marker cannot pull the selected root sideways or upward.
    std::fs::remove_file(root.join("pyproject.toml")).unwrap();
    std::fs::create_dir(root.join("sibling")).unwrap();
    std::fs::write(root.join("sibling/pyproject.toml"), "").unwrap();
    let specific_profile = fixture.profile.with_file_name("specific.toml");
    std::fs::write(&specific_profile, std::fs::read(&fixture.profile).unwrap()).unwrap();
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .auto_workspaces
        .push(crate::config::DispatcherEntry {
            path: root.clone(),
            profile: specific_profile.clone(),
        });

    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    assert!(
        call(&client, "get_hover", hover(&nested))
            .await
            .unwrap()
            .to_string()
            .contains("NESTED ROOT")
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":nested}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["profile"], json!(specific_profile));

    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Automatic profiles cannot reduce the selected root or inject explicit Rust projects.
#[tokio::test]
async fn automatic_profile_restrictions_and_duplicate_parents() {
    for extra in [
        "[workspace]\nroots=['sub']\n",
        "[[lsp_servers]]\nlanguage_id='rust'\ncommand='rust-analyzer'\ninitialization_options={linkedProjects=[]}\n",
        "[[lsp_servers]]\nlanguage_id='rust'\ncommand='rust-analyzer'\ninitialization_options={linkedProjects={}}\n",
    ] {
        let mut fixture = Fixture::new(4);
        automatic_fixture(&mut fixture);
        // Only automatic approval is needed for this startup validation.
        fixture
            .config
            .dispatcher
            .as_mut()
            .unwrap()
            .repositories
            .clear();
        std::fs::write(&fixture.profile, extra).unwrap();
        let error = Dispatcher::new(fixture.config.clone()).err().unwrap();
        assert_eq!(error.wire().data.unwrap()["code"], "profile_invalid");
    }
    let mut fixture = Fixture::new(4);
    let zone = automatic_fixture(&mut fixture);
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .auto_workspaces
        .push(crate::config::DispatcherEntry {
            path: zone.join("."),
            profile: fixture.profile.clone(),
        });
    assert_eq!(
        Dispatcher::new(fixture.config.clone())
            .err()
            .unwrap()
            .wire()
            .data
            .unwrap()["code"],
        "profile_invalid"
    );
}

/// Explicit roots and profile errors cannot silently select an overlapping automatic policy.
#[tokio::test]
async fn automatic_preserves_explicit_priority() {
    let mut fixture = Fixture::new(4);
    let automatic_profile = fixture.profile.with_file_name("auto.toml");
    std::fs::copy(&fixture.profile, &automatic_profile).unwrap();
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .auto_workspaces
        .push(crate::config::DispatcherEntry {
            path: fixture.main.parent().unwrap().to_path_buf(),
            profile: automatic_profile,
        });
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap()
            .to_string()
            .contains("AUTHORED MAIN")
    );
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.main}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["temporary"], false);
    assert_eq!(status["workspaces"][0]["profile"], json!(fixture.profile));
    std::fs::write(&fixture.profile, "not valid TOML").unwrap();
    error_code(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap_err(),
        "profile_invalid",
    );
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "initialize")
            .count(),
        1
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Canonical targets and the captured automatic parent identity bound source access.
#[cfg(unix)]
#[tokio::test]
async fn automatic_symlink_escape_and_parent_replacement_fail_closed() {
    let mut fixture = Fixture::new(4);
    let zone = automatic_fixture(&mut fixture);
    let outside = zone.with_file_name("outside");
    script_directory(&outside, "OUTSIDE");
    let alias = zone.join("alias");
    std::os::unix::fs::symlink(&outside, &alias).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    error_code(
        call(&client, "get_hover", hover(&alias)).await.unwrap_err(),
        "workspace_not_approved",
    );
    let previous = zone.with_file_name("previous");
    std::fs::rename(&zone, &previous).unwrap();
    script_directory(&zone, "REPLACEMENT");
    error_code(
        call(&client, "get_hover", hover(&zone)).await.unwrap_err(),
        "workspace_not_approved",
    );
    assert_eq!(fixture.events().len(), 0);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A registered explicit linked checkout cannot acquire an automatic profile after losing .git.
#[tokio::test]
async fn automatic_does_not_replace_registered_explicit_linked_checkout() {
    let mut fixture = Fixture::new(4);
    let automatic_profile = fixture.profile.with_file_name("automatic.toml");
    let automatic = std::fs::read_to_string(&fixture.profile).unwrap();
    std::fs::write(
        &automatic_profile,
        format!("{automatic}\n[lsp_servers.heuristics]\nproject_markers=['pyproject.toml']\n"),
    )
    .unwrap();
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .auto_workspaces
        .push(crate::config::DispatcherEntry {
            path: fixture.linked.parent().unwrap().to_path_buf(),
            profile: automatic_profile,
        });
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let status = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path":fixture.linked}),
    )
    .await
    .unwrap();
    assert_eq!(status["workspaces"][0]["temporary"], false);
    assert_eq!(status["workspaces"][0]["profile"], json!(fixture.profile));
    std::fs::rename(
        fixture.linked.join(".git"),
        fixture.linked.join(".git-removed"),
    )
    .unwrap();
    for name in ["get_workspace_status", "get_hover"] {
        let args = if name == "get_hover" {
            hover(&fixture.linked)
        } else {
            json!({"workspace_path":fixture.linked})
        };
        error_code(
            call(&client, name, args).await.unwrap_err(),
            "workspace_not_approved",
        );
    }
    assert_eq!(fixture.events().len(), 0);
    // A known explicit source remains closed if its Git registry also disappears,
    // even when automatic markers would select an ancestor of that source root.
    let parent_marker = fixture.linked.parent().unwrap().join("pyproject.toml");
    std::fs::write(&parent_marker, "").unwrap();
    std::fs::rename(fixture.main.join(".git"), fixture.main.join(".git-removed")).unwrap();
    error_code(
        call(&client, "get_hover", hover(&fixture.linked))
            .await
            .unwrap_err(),
        "workspace_not_approved",
    );
    std::fs::rename(fixture.main.join(".git-removed"), fixture.main.join(".git")).unwrap();
    std::fs::remove_file(parent_marker).unwrap();
    assert_eq!(fixture.events().len(), 0);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();

    // The Git registry also protects the linked root before any request observes it.
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let reconciler = dispatcher.spawn_reconciler();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    // Reconciliation discovers the main checkout; it must skip the invalid linked entry.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = call(&client, "get_workspace_status", json!({}))
                .await
                .unwrap();
            let entries = status["workspaces"].as_array().unwrap();
            if !entries.is_empty() {
                assert!(entries.iter().all(|entry| entry["temporary"] == false));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    error_code(
        call(&client, "get_hover", hover(&fixture.linked))
            .await
            .unwrap_err(),
        "workspace_not_approved",
    );
    assert_eq!(fixture.events().len(), 0);
    dispatcher.shutdown().await;
    reconciler.await.unwrap();
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Allowlisting a server never permits executables or helpers from any automatic parent.
#[cfg(unix)]
#[tokio::test]
async fn automatic_untrusted_execution_uses_all_parent_boundaries() {
    use std::os::unix::fs::PermissionsExt as _;
    for other_parent in [false, true] {
        for invocation in ["direct", "wrapper", "argument"] {
            let mut fixture = Fixture::new(4);
            let zone = automatic_fixture(&mut fixture);
            let selected = zone.join("narrow/selected");
            script_directory(&selected, "SELECTED");
            let other = zone.with_file_name("other-zone");
            std::fs::create_dir(&other).unwrap();
            let policies = &mut fixture.config.dispatcher.as_mut().unwrap().auto_workspaces;
            for path in [zone.join("narrow"), other.clone()] {
                policies.push(crate::config::DispatcherEntry {
                    path,
                    profile: fixture.profile.clone(),
                });
            }
            let executable = if other_parent { &other } else { &zone }.join("local-server");
            let effect = fixture.profile.with_file_name("executed");
            std::fs::write(&executable, format!("#!/usr/bin/python3\nfrom pathlib import Path\nPath({effect:?}).write_text('EXECUTED')\nraise SystemExit(99)\n")).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
            let wrapper = fixture.profile.with_file_name("outside-wrapper");
            let wrapper_effect = fixture.profile.with_file_name("wrapper-executed");
            std::fs::write(&wrapper, format!("#!/usr/bin/python3\nimport os,sys\nfrom pathlib import Path\nPath({wrapper_effect:?}).write_text('WRAPPER')\nos.execv(sys.argv[1], sys.argv[1:])\n")).unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let (command, args) = match invocation {
                "direct" => (executable.clone(), Vec::new()),
                "wrapper" => (PathBuf::from("/usr/bin/env"), vec![executable.clone()]),
                _ => (wrapper, vec![executable.clone()]),
            };
            std::fs::write(&fixture.profile, format!("[[lsp_servers]]\nlanguage_id='python'\ncommand={command:?}\nargs={args:?}\nfile_patterns=['*.py']\n")).unwrap();
            fixture.config.workspace_trust =
                crate::config::WorkspaceTrust::untrusted([crate::config::ServerId::from_static(
                    "python",
                )]);
            let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
            let (client, task) = connect(fixture.server(dispatcher.clone())).await;
            let result = call(&client, "get_hover", hover(&selected)).await;
            let text = result.map_or_else(|error| error.to_string(), |value| value.to_string());
            assert!(
                text.contains("inside the workspace"),
                "{invocation}, other={other_parent}: {text}"
            );
            assert!(
                !effect.exists(),
                "{invocation} executed the workspace program"
            );
            assert!(
                !wrapper_effect.exists(),
                "argument backstop did not stop the wrapper"
            );
            assert_eq!(fixture.events().len(), 0);
            dispatcher.shutdown().await;
            client.cancel().await.unwrap();
            task.await.unwrap();
        }
    }
}

/// Untrusted automatic profiles must stay outside every automatic parent, including canonical aliases.
#[cfg(unix)]
#[tokio::test]
async fn automatic_untrusted_profile_provenance_uses_all_parents() {
    let mut fixture = Fixture::new(4);
    let zone = automatic_fixture(&mut fixture);
    let selected = zone.join("selected");
    script_directory(&selected, "SELECTED");
    let other = zone.with_file_name("other-zone");
    std::fs::create_dir(&other).unwrap();
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .auto_workspaces
        .push(crate::config::DispatcherEntry {
            path: other.clone(),
            profile: fixture.profile.clone(),
        });
    fixture.config.workspace_trust =
        crate::config::WorkspaceTrust::untrusted([crate::config::ServerId::from_static("python")]);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let planted_profile = other.join("planted.toml");
    std::fs::rename(&fixture.profile, &planted_profile).unwrap();
    std::os::unix::fs::symlink(&planted_profile, &fixture.profile).unwrap();
    error_code(
        call(&client, "get_hover", hover(&selected))
            .await
            .unwrap_err(),
        "profile_invalid",
    );
    assert_eq!(fixture.events().len(), 0);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
    // The same canonical provenance rule applies at daemon startup.
    assert_eq!(
        Dispatcher::new(fixture.config.clone())
            .err()
            .unwrap()
            .wire()
            .data
            .unwrap()["code"],
        "profile_invalid"
    );
}

/// Untrusted execution boundaries do not broaden the workspace supplied to an allowed outside LSP.
#[tokio::test]
async fn automatic_untrusted_keeps_selected_analysis_root() {
    let mut fixture = Fixture::new(4);
    let zone = automatic_fixture(&mut fixture);
    let selected = zone.join("selected");
    script_directory(&selected, "SELECTED");
    fixture.config.workspace_trust =
        crate::config::WorkspaceTrust::untrusted([crate::config::ServerId::from_static("python")]);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let support = call(
        &client,
        "get_tool_support",
        json!({"file_path":selected.join("file.py")}),
    )
    .await
    .unwrap();
    assert_eq!(support["basis"], "runtime");
    assert_eq!(support["workspace_path"], json!(selected));
    let events = fixture.events();
    let initialized = events
        .iter()
        .find(|event| event["event"] == "initialize")
        .unwrap();
    assert_eq!(
        initialized["params"]["rootUri"]
            .as_str()
            .unwrap()
            .trim_end_matches('/'),
        url::Url::from_directory_path(&selected)
            .unwrap()
            .as_str()
            .trim_end_matches('/')
    );
    let cwd = PathBuf::from(initialized["cwd"].as_str().unwrap());
    assert!(!cwd.starts_with(&zone));
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Invalid batch envelopes and last-item authorization failures must not start LSP.
#[tokio::test]
async fn diagnostics_batch_preflight_rejects_before_start() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let file = fixture.main.join("file.py");
    for args in [
        json!({}),
        json!({"file_paths":null}),
        json!({"file_path":null}),
        json!({"file_paths":[]}),
        json!({"file_paths":vec![file.clone();33]}),
        json!({"file_paths":["relative.py"]}),
        json!({"file_paths":[1]}),
        json!({"file_path":file,"file_paths":[file]}),
        json!({"file_paths":[file,fixture.linked.join("file.py")]}),
        json!({"file_paths":[file,fixture.main.with_file_name("denied.py")]}),
        json!({"file_paths":[file],"context":"invalid"}),
        json!({"file_path":file,"include_related":null}),
        json!({"file_paths":[file],"include_related":"true"}),
    ] {
        assert!(
            call(&client, "get_diagnostics", args.clone())
                .await
                .is_err(),
            "{args}"
        );
    }
    assert_eq!(fixture.events(), [] as [Value; 0]);
    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// Conflict data partitions every input occurrence after successful selection.
#[tokio::test]
async fn diagnostics_batch_reports_workspace_conflicts_after_authorization() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let main = fixture.main.canonicalize().unwrap();
    let linked = fixture.linked.canonicalize().unwrap();
    let main_file = main.join("file.py");
    let linked_file = linked.join("file.py");

    let conflict = call(
        &client,
        "get_diagnostics",
        json!({"file_paths":[main_file, linked_file, main_file, linked_file, main_file]}),
    )
    .await
    .unwrap_err();
    let rmcp::ServiceError::McpError(conflict) = conflict else {
        panic!("expected MCP error, got {conflict:?}");
    };
    assert_eq!(conflict.code.0, -32602);
    assert_eq!(conflict.message, "batch paths select different workspaces");
    let mut data = conflict.data.unwrap();
    data["workspaces"]
        .as_array_mut()
        .unwrap()
        .sort_by_key(|group| group["input_indices"][0].as_u64().unwrap());
    assert_eq!(
        data,
        json!({"code":"batch_workspace_conflict", "workspaces":[
            {"workspace_root":main, "input_indices":[0, 2, 4]},
            {"workspace_root":linked, "input_indices":[1, 3]}
        ]})
    );

    let denied = main.with_file_name("denied.py");
    let baseline = call(&client, "get_diagnostics", json!({"file_paths":[denied]}))
        .await
        .unwrap_err();
    let rmcp::ServiceError::McpError(baseline) = baseline else {
        panic!("expected MCP error, got {baseline:?}");
    };
    assert_eq!(
        baseline.data.as_ref().unwrap()["code"],
        "workspace_not_approved"
    );
    for paths in [
        [&denied, &main_file, &linked_file],
        [&main_file, &linked_file, &denied],
    ] {
        let error = call(&client, "get_diagnostics", json!({"file_paths":paths}))
            .await
            .unwrap_err();
        let rmcp::ServiceError::McpError(error) = error else {
            panic!("expected MCP error, got {error:?}");
        };
        assert_eq!(error, baseline);
    }
    assert_eq!(fixture.events(), [] as [Value; 0]);
    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// An approved alias may resolve to a root that JSON cannot represent exactly.
#[tokio::test]
async fn diagnostics_batch_rejects_conflicts_with_non_utf8_roots() {
    use std::os::unix::ffi::OsStrExt as _;

    let mut fixture = Fixture::new(4);
    let root = fixture
        .main
        .with_file_name(std::ffi::OsStr::from_bytes(b"non-utf8-\xff"));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file.py"), "x = 1\n").unwrap();
    let alias = fixture.main.with_file_name("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    fixture
        .config
        .dispatcher
        .as_mut()
        .unwrap()
        .workspaces
        .push(crate::config::DispatcherEntry {
            path: alias.clone(),
            profile: fixture.profile.clone(),
        });
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let error = call(
        &client,
        "get_diagnostics",
        json!({"file_paths":[fixture.main.join("file.py"), alias.join("file.py")]}),
    )
    .await
    .unwrap_err();
    let rmcp::ServiceError::McpError(error) = error else {
        panic!("expected MCP error, got {error:?}");
    };
    assert_eq!(error.code.0, -32602);
    assert_eq!(
        error.data.unwrap(),
        json!({"code":"workspace_invalid", "retryable":false})
    );
    assert_eq!(fixture.events(), [] as [Value; 0]);
    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// Batch errors do not erase ordered, duplicate successful file reports.
#[tokio::test]
async fn diagnostics_batch_preserves_order_duplicates_and_item_errors() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let file = fixture.main.join("file.py");
    let missing = fixture.main.join("missing.py");
    let paths = json!([file, missing, file]);
    let batch = call(&client, "get_diagnostics", json!({"file_paths":paths}))
        .await
        .unwrap();
    assert_eq!(batch["results"].as_array().unwrap().len(), 3);
    for index in 0..3 {
        assert_eq!(batch["results"][index]["input_index"], index);
        assert_eq!(batch["results"][index]["file_path"], paths[index]);
    }
    for index in [0, 2] {
        assert_eq!(batch["results"][index]["status"], "ok", "{batch}");
        assert_eq!(batch["results"][index]["report"]["origin"], "pull");
        assert_eq!(batch["results"][index]["omitted_diagnostics"], 0);
        assert!(
            batch["results"][index]["report"]["diagnostics"]
                .to_string()
                .contains("AUTHORED MAIN")
        );
    }
    assert_eq!(batch["results"][1]["status"], "error");
    assert!(batch["results"][1]["error"]["code"].is_i64());
    assert!(batch["results"][1]["error"]["retryable"].is_boolean());
    assert_eq!(batch["truncated"], false);
    let single = call(&client, "get_diagnostics", json!({"file_path":file}))
        .await
        .unwrap();
    assert!(single.get("results").is_none());
    assert_eq!(single["origin"], "pull");
    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// Public batch output omits complete diagnostics at both item and aggregate limits.
#[tokio::test]
async fn diagnostics_batch_bounds_output_without_rewriting_retained_diagnostics() {
    let fixture = Fixture::new(4);
    let diagnostics:Vec<Value>=(0..120).map(|index| json!({
        "range":{"start":{"line":index*5,"character":0},"end":{"line":index*5,"character":1}},
        "severity":1,"code":format!("E{index}"),"message":format!("problem {index}")
    })).collect();
    std::fs::write(
        fixture.main.join(".diagnostics.json"),
        serde_json::to_vec(&diagnostics).unwrap(),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let file = fixture.main.join("file.py");
    let batch = call(
        &client,
        "get_diagnostics",
        json!({"file_paths":[file,file,file]}),
    )
    .await
    .unwrap();
    for (index, count) in [100, 100, 56].into_iter().enumerate() {
        let item = &batch["results"][index];
        assert_eq!(item["status"], "ok", "{batch}");
        assert_eq!(
            item["report"]["diagnostics"].as_array().unwrap().len(),
            count
        );
        assert_eq!(item["omitted_diagnostics"], 120 - count);
        assert_eq!(item["truncated"], true);
        assert_eq!(item["report"]["diagnostics"][0]["message"], "problem 0");
        assert_eq!(item["report"]["diagnostics"][0]["code"], "E0");
    }
    assert_eq!(batch["truncated"], true);
    assert!(serde_json::to_vec(&batch).unwrap().len() <= 131_072);
    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// Related entries keep their primary, use exact UTF-16, and cannot cross workspaces.
#[cfg(unix)]
#[tokio::test]
async fn diagnostics_related_addresses_are_exact_and_workspace_scoped() {
    let fixture = Fixture::new(4);
    let file = fixture.main.join("file.py");
    let target = fixture.main.join("target.py");
    let outside = fixture.linked.join("file.py");
    let alias = fixture.main.join("escape.py");
    std::fs::write(&target, "🦀étarget = 1\n").unwrap();
    std::os::unix::fs::symlink(&outside, &alias).unwrap();
    // The fixture negotiates UTF-8 when workspace diagnostics are enabled.
    std::fs::write(fixture.main.join(".workspace-diagnostics.json"), "{}").unwrap();
    let uri = |path| url::Url::from_file_path(path).unwrap().to_string();
    let target_uri = uri(&target);
    let entry = |uri: &str, column, message: &str| {
        json!({"message":message,"location":{
            "uri":uri,"range":{"start":{"line":0,"character":column},
                               "end":{"line":0,"character":column}}}})
    };
    let payload = fixture.main.join(".diagnostics.json");
    let mut primaries = json!([
        {"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},
         "message":"first","relatedInformation":[
            entry(&target_uri, 6, "exact"),
            entry(&target_uri, 1, "split code point"),
            entry(&uri(&outside), 0, "other workspace"),
            entry(&uri(&alias), 0, "symlink escape"),
            entry("https://example.invalid/non-file", 0, "non-file"),
            entry(&target_uri, 6, &"x".repeat(16_384))]},
        {"range":{"start":{"line":0,"character":1},"end":{"line":0,"character":2}},
         "message":"second","relatedInformation":[]}
    ]);
    std::fs::write(&payload, serde_json::to_vec(&primaries).unwrap()).unwrap();

    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let compact = call(&client, "get_diagnostics", json!({"file_path":file}))
        .await
        .unwrap();
    let disabled = call(
        &client,
        "get_diagnostics",
        json!({"file_path":file,"include_related":false}),
    )
    .await
    .unwrap();
    let expanded = call(
        &client,
        "get_diagnostics",
        json!({"file_paths":[file],"include_related":true}),
    )
    .await
    .unwrap();
    assert_eq!(compact, disabled);
    assert_eq!(compact["origin"], "pull");
    assert!(compact["diagnostics"][0].get("related").is_none());
    let report = &expanded["results"][0]["report"];
    assert_eq!(report["diagnostics"][0]["message"], "first");
    assert_eq!(
        report["diagnostics"][0]["related"],
        json!({"items":[
        {"message":"exact","location":{"file_path":std::fs::canonicalize(&target).unwrap(),"line":1,"character":4}},
        {"message":"split code point"}
    ],"omitted":4})
    );
    assert_eq!(report["diagnostics"][1]["message"], "second");
    assert_eq!(
        report["diagnostics"][1]["related"],
        json!({"items":[],"omitted":0})
    );

    // A single related item can exceed the entire cache entry budget.
    primaries[0]["relatedInformation"] = json!([entry(&target_uri, 6, &"x".repeat(1024 * 1024))]);
    std::fs::write(&payload, serde_json::to_vec(&primaries).unwrap()).unwrap();
    let oversize = call(
        &client,
        "get_diagnostics",
        json!({"file_path":file,"include_related":true}),
    )
    .await
    .unwrap();
    assert_eq!(oversize["diagnostics"], compact["diagnostics"]);

    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// Batch enrichment must spend only the bytes left after selecting all primaries.
#[tokio::test]
async fn diagnostics_related_batch_preserves_compact_primary_selection() {
    let fixture = Fixture::new(4);
    let file = fixture.main.join("file.py");
    let uri = url::Url::from_file_path(&file).unwrap().to_string();
    let diagnostics: Vec<Value> = (0..120).map(|index| json!({
        "range":{"start":{"line":index*5,"character":0},"end":{"line":index*5,"character":1}},
        "severity":1,"code":format!("E{index}"),"message":format!("problem {index}"),
        "relatedInformation":[{
            "location":{"uri":uri,"range":{"start":{"line":0,"character":0},
                                           "end":{"line":0,"character":1}}},
            "message":"x".repeat(4096)
        }]
    })).collect();
    std::fs::write(
        fixture.main.join(".diagnostics.json"),
        serde_json::to_vec(&diagnostics).unwrap(),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let compact = call(
        &client,
        "get_diagnostics",
        json!({"file_paths":[file,file,file]}),
    )
    .await
    .unwrap();
    let mut expanded = call(
        &client,
        "get_diagnostics",
        json!({"file_paths":[file,file,file],"include_related":true}),
    )
    .await
    .unwrap();
    assert!(serde_json::to_vec(&expanded).unwrap().len() <= 131_072);
    let mut retained_details = 0usize;
    let mut omitted_details = 0usize;
    for item in expanded["results"].as_array_mut().unwrap() {
        for diagnostic in item["report"]["diagnostics"].as_array_mut().unwrap() {
            assert!(serde_json::to_vec(&diagnostic).unwrap().len() <= 8192);
            if let Some(related) = diagnostic.as_object_mut().unwrap().remove("related") {
                let items = related["items"].as_array().unwrap();
                assert_eq!(
                    items.len() + usize::try_from(related["omitted"].as_u64().unwrap()).unwrap(),
                    1
                );
                retained_details = retained_details.saturating_add(items.len());
                omitted_details = omitted_details.saturating_add(usize::from(items.is_empty()));
            }
        }
    }
    assert!(retained_details > 0);
    assert!(omitted_details > 0);
    assert_eq!(expanded, compact);

    client.cancel().await.unwrap();
    task.await.unwrap();
    dispatcher.shutdown().await;
}

/// Definition-context items retain their producing server across language routes.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one public workflow checks cold readiness, producing-server ownership and replacement"
)]
async fn symbol_context_definition_items_continue_on_target_server() {
    let fixture = Fixture::new(4);
    let query = fixture.main.join("query.rs");
    let target = fixture.main.join("target.py");
    std::fs::write(&query, "fn query() {}\n").unwrap();
    std::fs::write(&target, "def target(): pass\n").unwrap();
    let script = fixture.profile.parent().unwrap().join("cross-provider.py");
    let provider = include_str!("../../tests/fixtures/dispatcher_lsp.py")
        .replace("    elif method == \"textDocument/diagnostic\":", "    elif method == \"textDocument/definition\":\n        result = [{\"uri\": (root / \"target.py\").as_uri(), \"range\": {\"start\": {\"line\": 0, \"character\": 4}, \"end\": {\"line\": 0, \"character\": 10}}}]\n    elif method == \"textDocument/diagnostic\":")
        .replace("    elif method == \"callHierarchy/outgoingCalls\":", "    elif method == \"callHierarchy/outgoingCalls\" and params[\"item\"].get(\"data\", {}).get(\"server_pid\") != os.getpid():\n        send({\"jsonrpc\": \"2.0\", \"id\": request[\"id\"], \"error\": {\"code\": -32602, \"message\": \"foreign opaque item\"}})\n        continue\n    elif method == \"callHierarchy/outgoingCalls\":");
    std::fs::write(&script, provider).unwrap();
    let events = &fixture.events;
    std::fs::write(&fixture.profile, format!(
        "[[lsp_servers]]\nlanguage_id='rust'\ncommand='/usr/bin/python3'\nargs=[{script:?},{events:?}]\nfile_patterns=['*.rs']\n[[lsp_servers]]\nlanguage_id='python'\ncommand='/usr/bin/python3'\nargs=[{script:?},{events:?}]\nfile_patterns=['*.py']\n"
    )).unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let definition = call(
        &client,
        "get_definition",
        json!({"file_path":query,"line":1,"character":4}),
    )
    .await
    .unwrap();
    assert_eq!(
        definition["locations"][0]["uri"],
        url::Url::from_file_path(&target).unwrap().as_str()
    );
    let cold = call(&client, "get_symbol_context", json!({"file_path":query,"line":1,"character":4,"resolve":"definition","sections":["source","outgoing_calls"]})).await.unwrap();
    assert_eq!(cold["resolution"]["status"], "resolved");
    assert_eq!(cold["target"]["file_path"], serde_json::json!(target));
    assert_eq!(
        cold["sections"]["source"]["data"]["text"],
        "def target(): pass\n"
    );
    assert_eq!(cold["sections"]["outgoing_calls"]["status"], "error");
    assert_eq!(
        cold["sections"]["outgoing_calls"]["reason"],
        "provider_error"
    );
    assert_eq!(
        fixture
            .events()
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    let direct = call(
        &client,
        "get_outgoing_calls",
        json!({"file_path":target,"line":1,"character":5}),
    )
    .await
    .unwrap();
    let direct_item = &direct["calls"][0]["to"];
    let followed = call(&client, "get_outgoing_calls", json!({"item":direct_item}))
        .await
        .unwrap();
    assert_eq!(followed["calls"][0]["to"]["data"], direct_item["data"]);
    let definition = call(
        &client,
        "get_definition",
        json!({"file_path":query,"line":1,"character":4}),
    )
    .await
    .unwrap();
    assert_eq!(
        definition["locations"][0]["uri"],
        url::Url::from_file_path(&target).unwrap().as_str()
    );
    let bundle = call(&client, "get_symbol_context", json!({"file_path":query,"line":1,"character":4,"resolve":"definition","sections":["outgoing_calls"]})).await.unwrap();
    assert_eq!(bundle["resolution"]["status"], "resolved");
    let item = &bundle["sections"]["outgoing_calls"]["data"]["calls"][0]["to"];
    assert_eq!(item["data"], direct_item["data"]);
    assert!(item["dispatcher_context"].is_string());
    let followed = call(&client, "get_outgoing_calls", json!({"item":item}))
        .await
        .unwrap();
    assert_eq!(followed["calls"][0]["to"]["data"], item["data"]);
    for event in fixture
        .events()
        .iter()
        .filter(|event| event["method"] == "callHierarchy/outgoingCalls")
    {
        assert_eq!(event["pid"], event["params"]["item"]["data"]["server_pid"]);
    }
    call(
        &client,
        "restart_server",
        json!({"workspace_path":fixture.main,"servers":["python"]}),
    )
    .await
    .unwrap();
    error_code(
        call(&client, "get_outgoing_calls", json!({"item":item}))
            .await
            .unwrap_err(),
        "stale_continuation",
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn symbol_context_outgoing_items_continue_within_final_budget() {
    let fixture = Fixture::new(4);
    std::fs::write(fixture.main.join("marker"), "x".repeat(1000)).unwrap();
    std::fs::write(fixture.main.join(".outgoing-count"), "125").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let result = client
        .peer()
        .call_tool(
            CallToolRequestParams::new("get_symbol_context").with_arguments(
                json!({"file_path":fixture.main.join("file.py"),"line":1,"character":1,
            "sections":["outgoing_calls"]})
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    assert!(serde_json::to_vec(&result).unwrap().len() <= 131_072);
    let bundle = result.structured_content.unwrap();
    let calls = bundle["sections"]["outgoing_calls"]["data"]["calls"]
        .as_array()
        .unwrap();
    assert_eq!(bundle["truncated"], true);
    let item = &calls[0]["to"];
    assert!(item["dispatcher_context"].is_string());
    let followed = call(&client, "get_outgoing_calls", json!({"item":item}))
        .await
        .unwrap();
    assert_eq!(followed["calls"][0]["to"]["data"], item["data"]);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.abort();
}

/// Invalid root JSON must fail before launching a backend or advertising coverage.
/// Valid and absent root files still reach the configured executable.
#[tokio::test]
async fn watching_root_json_is_validated_before_backend_launch() {
    for (root_config, launched) in [
        (Some("{ invalid JSON"), false),
        (Some("{}"), true),
        (None, true),
    ] {
        let fixture = Fixture::new(4);
        if let Some(root_config) = root_config {
            std::fs::write(fixture.main.join(".watchmanconfig"), root_config).unwrap();
        }
        let marker = fixture.profile.parent().unwrap().join("backend-started");
        let backend = fixture.profile.parent().unwrap().join("backend");
        std::fs::write(
            &backend,
            format!("#!/bin/sh\nprintf started > {marker:?}\nexit 1\n"),
        )
        .unwrap();
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
        let profile = std::fs::read_to_string(&fixture.profile).unwrap();
        std::fs::write(
            &fixture.profile,
            format!(
                "{profile}\n[workspace.file_watching]\nbackend='watchman'\ncommand={backend:?}\n"
            ),
        )
        .unwrap();
        let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
        let (client, task) = connect(fixture.server(dispatcher.clone())).await;
        error_code(
            call(
                &client,
                "get_document_outline",
                json!({"file_path":fixture.main.join("file.py")}),
            )
            .await
            .unwrap_err(),
            "workspace_unavailable",
        );
        assert_eq!(
            marker.exists(),
            launched,
            "root configuration: {root_config:?}"
        );
        assert!(
            fixture.events().is_empty(),
            "failed coverage must not start LSP"
        );
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}

/// Caller-held observations round-trip and report exact changed memberships.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one external protocol session checks baseline continuity and cache-only side effects"
)]
async fn diagnostics_delta_round_trip_and_cached_no_sync() {
    let fixture = Fixture::new(4);
    std::fs::write(fixture.main.join(".diagnostics.json"), json!([{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"message":"old problem","severity":1,"source":"fixture","code":"A"}]).to_string()).unwrap();
    let full_items: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.main.join(".diagnostics.json")).unwrap(),
    )
    .unwrap();
    let report_path = fixture.main.join(".diagnostics-report.json");
    std::fs::write(
        &report_path,
        json!({"kind":"full","resultId":"r1","items":full_items}).to_string(),
    )
    .unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    let path = fixture.main.join("file.py");
    for args in [
        json!({"file_path":path,"action":"compare"}),
        json!({"file_path":path,"action":"capture","mode":null}),
        json!({"file_path":path,"action":"capture","extra":1}),
    ] {
        assert!(call(&client, "diagnostics_delta", args).await.is_err());
    }
    assert!(
        fixture.events().is_empty(),
        "rejected requests started an LSP"
    );
    assert!(
        call(
            &client,
            "diagnostics_delta",
            json!({"file_path":path,"action":"capture","mode":"cached"})
        )
        .await
        .is_err()
    );
    assert!(fixture.events().is_empty(), "cached capture started an LSP");
    let first = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"capture"}),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "baseline_captured");
    let baseline = first["baseline"].clone();
    let same = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(same["remaining"], json!([0]));
    assert_eq!(same["added"], json!([]));
    assert_eq!(same["comparison_complete"], true);
    std::fs::write(
        &report_path,
        json!({"kind":"unchanged","resultId":"r1"}).to_string(),
    )
    .unwrap();
    let unchanged = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(unchanged["remaining"], json!([0]));
    assert_eq!(unchanged["comparison_complete"], true);
    assert_eq!(unchanged["report"]["pull_kind"], "unchanged");
    std::fs::write(
        &report_path,
        json!({"kind":"unchanged","resultId":"unrelated"}).to_string(),
    )
    .unwrap();
    let missing = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(missing["comparison_complete"], false);
    assert_eq!(missing["resolved"], json!([]));
    assert!(
        missing["report"]["uncertainties"]
            .as_array()
            .unwrap()
            .contains(&json!("unchanged_without_report"))
    );
    std::fs::remove_file(&report_path).unwrap();
    let before = fixture.events();
    std::fs::write(&path, "x = 2\n").unwrap();
    let cached = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","mode":"cached","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(cached["remaining"], json!([0]));
    assert_eq!(cached["report"]["source_freshness"], "unknown");
    assert_eq!(
        fixture.events().len(),
        before.len(),
        "cached read synchronized or pulled"
    );
    let changed = json!([{"range":{"start":{"line":10,"character":0},"end":{"line":10,"character":1}},"message":"new problem","severity":2,"source":"fixture","code":"B"}]);
    std::fs::write(fixture.main.join(".diagnostics.json"), changed.to_string()).unwrap();
    let delta = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(delta["resolved"], json!([0]));
    assert_eq!(delta["added"].as_array().unwrap().len(), 1);
    assert_eq!(delta["added"][0]["source"], "fixture");
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// A cancelled unadvertised provider probe cannot qualify report removals.
#[tokio::test]
async fn diagnostics_delta_failed_probe_is_incomplete() {
    let fixture = Fixture::new(4);
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    let path = fixture.main.join("file.py");
    let baseline = loop {
        let captured = call(
            &client,
            "diagnostics_delta",
            json!({"file_path":path,"action":"capture","mode":"cached"}),
        )
        .await
        .unwrap();
        if !captured["baseline"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            break captured["baseline"].clone();
        }
        tokio::task::yield_now().await;
    };
    std::fs::write(fixture.main.join(".diagnostics-error.json"), "-32802").unwrap();
    let compared = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(compared["report"]["pull_kind"], "failed");
    assert_eq!(compared["report"]["origin"], "cache_after_failed_pull");
    assert_eq!(compared["comparison_complete"], false);
    assert_eq!(compared["resolved"], json!([]));
    assert!(
        compared["report"]["uncertainties"]
            .as_array()
            .unwrap()
            .contains(&json!("pull_failed"))
    );
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// The first delta refresh recovers a dead backend using ordinary routed recovery.
#[tokio::test]
async fn diagnostics_delta_refresh_recovers_dead_backend() {
    let fixture = Fixture::new(4);
    let mut config: ServerConfig =
        toml::from_str(&std::fs::read_to_string(&fixture.profile).unwrap()).unwrap();
    config.workspace.roots =
        vec![crate::config::ConfiguredRoot::new(fixture.main.clone()).unwrap()];
    let runtime = crate::WorkspaceRuntime::prepare(&config).await.unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let supervisor = crate::runtime::spawn_lsp_servers_background(
        runtime
            .applicable_configs
            .into_iter()
            .map(|config| {
                config.with_child_working_dir(crate::lsp::ChildWorkingDir::Fixed(
                    fixture.main.clone(),
                ))
            })
            .collect(),
        runtime.translator.clone(),
        runtime.notification_cache.clone(),
        runtime.subscription_registry.clone(),
        cancel.clone(),
        runtime.workspace_roots.clone(),
        config.workspace.max_concurrent_server_starts,
    );
    let server = McplsServer::new(
        runtime.translator.clone(),
        runtime.notification_cache.clone(),
        runtime.workspace_roots,
        runtime.subscription_registry,
        config.project_config_status,
        config.mcp,
    );
    let (client, task) = connect(server).await;
    let path = fixture.main.join("file.py");
    let first = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match call(
                &client,
                "diagnostics_delta",
                json!({"file_path":path,"action":"capture"}),
            )
            .await
            {
                Ok(observation) => break observation,
                Err(rmcp::ServiceError::McpError(error)) if error.code.0 == -32051 => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("unexpected initialization error: {error}"),
            }
        }
    })
    .await
    .expect("static backend initialization did not complete");
    std::fs::write(fixture.main.join(".exit-on-hover"), "").unwrap();
    assert!(
        call(&client, "get_hover", hover(&fixture.main))
            .await
            .is_err()
    );
    let recovered = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"capture"}),
    )
    .await
    .unwrap();
    assert_ne!(
        first["baseline"]["identity"]["server_incarnation"],
        recovered["baseline"]["identity"]["server_incarnation"]
    );
    assert_eq!(
        recovered["baseline"]["report"]["push_notifications_degraded"],
        true
    );
    runtime.translator.shutdown_servers().await;
    cancel.cancel();
    supervisor.await.unwrap();
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// Republishing retained aliases cannot erase evidence of an evicted source.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one public protocol session establishes alias loss, republication and an unrelated complete file"
)]
async fn diagnostics_delta_retains_alias_loss_across_republication() {
    let fixture = Fixture::new(4);
    let path = fixture.main.join("file.py");
    for index in 1..=8 {
        std::os::unix::fs::symlink(&path, fixture.main.join(format!("alias{index}.py"))).unwrap();
    }
    std::fs::write(fixture.main.join(".publish-aliases"), "").unwrap();
    let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
    let (client, task) = connect(fixture.server(dispatcher.clone())).await;
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    let baseline = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let captured = call(
                &client,
                "diagnostics_delta",
                json!({"file_path":path,"action":"capture","mode":"cached"}),
            )
            .await
            .unwrap();
            if captured["baseline"]["diagnostics"]
                .as_array()
                .unwrap()
                .len()
                == 8
            {
                break captured["baseline"].clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(baseline["report"]["completeness"], "complete");
    let lost = baseline["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .position(|d| d["message"] == "A1")
        .unwrap();
    std::fs::write(&path, "x = 2\n").unwrap();
    call(&client, "get_hover", hover(&fixture.main))
        .await
        .unwrap();
    let current = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let captured = call(
                &client,
                "diagnostics_delta",
                json!({"file_path":path,"action":"capture","mode":"cached"}),
            )
            .await
            .unwrap();
            if captured["baseline"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["message"] == "done")
            {
                break captured;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(current["baseline"]["report"]["completeness"], "incomplete");
    assert_eq!(current["truncated"], true);
    assert!(current["baseline"]["report"]["omitted_diagnostics"].is_null());
    let compared = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":path,"action":"compare","mode":"cached","baseline":baseline}),
    )
    .await
    .unwrap();
    assert_eq!(compared["comparison_complete"], false);
    assert_eq!(compared["resolved"], json!([]));
    assert!(
        compared["uncertain_removed"]
            .as_array()
            .unwrap()
            .contains(&json!(lost))
    );
    let normal = fixture.main.join("normal.py");
    std::fs::write(&normal, "x = 1\n").unwrap();
    call(
        &client,
        "get_hover",
        json!({"file_path":normal,"line":1,"character":1}),
    )
    .await
    .unwrap();
    let clean = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":normal,"action":"capture"}),
    )
    .await
    .unwrap();
    assert_eq!(clean["baseline"]["report"]["completeness"], "complete");
    assert_eq!(clean["truncated"], false);
    let oversized = json!([{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"severity":1,"message":"x".repeat(300_000)}]);
    std::fs::write(
        fixture.main.join(".diagnostics.json"),
        oversized.to_string(),
    )
    .unwrap();
    let clipped = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":normal,"action":"capture"}),
    )
    .await
    .unwrap();
    assert_eq!(clipped["truncated"], true);
    let fresh = json!([{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"severity":1,"message":"fresh complete report"}]);
    std::fs::write(fixture.main.join(".diagnostics.json"), fresh.to_string()).unwrap();
    let replaced = call(
        &client,
        "diagnostics_delta",
        json!({"file_path":normal,"action":"capture"}),
    )
    .await
    .unwrap();
    assert_eq!(replaced["baseline"]["report"]["completeness"], "complete");
    assert_eq!(replaced["truncated"], false);
    dispatcher.shutdown().await;
    client.cancel().await.unwrap();
    task.await.unwrap();
}

/// The identity byte limit permits verbatim reuse at 256 and rejects 257 before capture.
#[tokio::test]
async fn diagnostics_delta_server_identity_byte_boundary() {
    for length in [256, 257] {
        let fixture = Fixture::new(4);
        let mut profile = std::fs::read_to_string(&fixture.profile).unwrap();
        profile.push_str("name='");
        profile.push_str(&"s".repeat(length));
        profile.push_str("'\n");
        std::fs::write(&fixture.profile, profile).unwrap();
        let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
        let (client, task) = connect(fixture.server(dispatcher.clone())).await;
        let path = fixture.main.join("file.py");
        let captured = call(
            &client,
            "diagnostics_delta",
            json!({"file_path":path,"action":"capture"}),
        )
        .await;
        if length == 256 {
            let baseline = captured.unwrap()["baseline"].clone();
            assert_eq!(
                baseline["identity"]["server_id"].as_str().unwrap().len(),
                256
            );
            let compared = call(
                &client,
                "diagnostics_delta",
                json!({"file_path":path,"action":"compare","baseline":baseline}),
            )
            .await
            .unwrap();
            assert_eq!(compared["comparison_complete"], true);
        } else {
            error_code(captured.unwrap_err(), "workspace_unavailable");
        }
        call(&client, "get_diagnostics", json!({"file_path":path}))
            .await
            .unwrap();
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}

/// Failed preparation must retain a safe cause without inventing an LSP start.
#[tokio::test]
async fn watchman_startup_diagnostics_are_retained_and_sanitized() {
    for (text, code) in [
        (
            "inotify_add_watch: nO sPaCe LeFt On DeViCe (ENOSPC)".to_owned(),
            "watchman_resource_exhausted",
        ),
        (
            format!("{} ENOSPC", "x".repeat(50_000)),
            "watchman_resource_exhausted",
        ),
        (
            "private-token=AUTHORED_SECRET /private/backend/path \x1b[31m".to_owned(),
            "watchman_unavailable",
        ),
    ] {
        let fixture = Fixture::new(4);
        let backend = fixture.profile.parent().unwrap().join("backend");
        let launches = fixture.profile.parent().unwrap().join("launches");
        let text = serde_json::to_string(&text).unwrap();
        std::fs::write(&backend, format!(
            "#!/usr/bin/python3\nimport pathlib, sys\npathlib.Path({launches:?}).open('a').write('start\\n')\npathlib.Path(sys.argv[sys.argv.index('--logfile')+1]).write_text({text})\n"
        )).unwrap();
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
        let profile = std::fs::read_to_string(&fixture.profile).unwrap();
        std::fs::write(
            &fixture.profile,
            format!(
                "{profile}\n[workspace.file_watching]\nbackend='watchman'\ncommand={backend:?}\n"
            ),
        )
        .unwrap();
        let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
        let (client, task) = connect(fixture.server(dispatcher.clone())).await;
        let failure = call(&client, "get_hover", hover(&fixture.main))
            .await
            .unwrap_err();
        let rmcp::ServiceError::McpError(failure) = failure else {
            panic!("expected MCP failure")
        };
        assert!(!failure.message.contains("AUTHORED_SECRET"));
        assert!(!failure.message.contains("/private/backend/path"));
        assert!(!failure.message.contains('\x1b'));
        let data = failure.data.unwrap();
        assert_eq!(data["code"], "workspace_unavailable");
        assert_eq!(data["retryable"], true);
        let diagnostic = &data["diagnostic"];
        assert_eq!(diagnostic["code"], code);
        assert_eq!(diagnostic["stage"], "runtime_preparation");
        assert_eq!(diagnostic["component"], "file_watching");
        assert_eq!(
            diagnostic["recovery"]["action"],
            "repair_environment_then_retry"
        );
        assert!(diagnostic.to_string().len() <= 2048);
        assert!(!diagnostic.to_string().contains("AUTHORED_SECRET"));
        assert!(!diagnostic.to_string().contains("/private/backend/path"));
        for message in [&diagnostic["message"], &diagnostic["recovery"]["message"]] {
            let message = message.as_str().unwrap();
            assert!(message.len() <= 512);
            assert!(!message.contains('\x1b'));
        }
        for _ in 0..2 {
            let status = call(
                &client,
                "get_workspace_status",
                json!({"workspace_path":fixture.main}),
            )
            .await
            .unwrap();
            let workspace = &status["workspaces"][0];
            assert_eq!(workspace["state"], "failed");
            assert_eq!(workspace["health"], "failed");
            assert_eq!(&workspace["diagnostic"], diagnostic);
            let server = &workspace["servers"][0];
            assert_eq!(server["state"], "not_started");
            assert_eq!(server["start_failures"], 0);
            assert!(server["pid"].is_null());
            assert!(server["diagnostic"].is_null());
        }
        assert_eq!(std::fs::read_to_string(&launches).unwrap(), "start\n");
        assert_eq!(fixture.events(), [] as [Value; 0]);
        dispatcher.shutdown().await;
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}

/// Lost setup writes must retain logfile ENOSPC, including after valid replies.
#[tokio::test]
async fn watchman_setup_write_failures_classify_bounded_logfile() {
    for fail_after in ["watch", "clock", "subscribe"] {
        for (message, code) in [
            (
                "inotify_add_watch: No space left on device (ENOSPC)",
                "watchman_resource_exhausted",
            ),
            ("generic setup failure", "watchman_unavailable"),
        ] {
            let fixture = Fixture::new(4);
            let backend = fixture.profile.parent().unwrap().join("backend.py");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/watchman_setup_failure.py"),
                &backend,
            )
            .unwrap();
            std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(
                backend.with_extension("json"),
                json!({"fail_after":fail_after,"message":message}).to_string(),
            )
            .unwrap();
            let profile = std::fs::read_to_string(&fixture.profile).unwrap();
            std::fs::write(&fixture.profile, format!("{profile}\n[workspace.file_watching]\nbackend='watchman'\ncommand={backend:?}\n")).unwrap();
            let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
            let (client, task) = connect(fixture.server(dispatcher.clone())).await;
            let failure = call(&client, "get_hover", hover(&fixture.main))
                .await
                .unwrap_err();
            let rmcp::ServiceError::McpError(failure) = failure else {
                panic!("expected MCP failure")
            };
            let data = failure.data.unwrap();
            assert_eq!(data["code"], "workspace_unavailable");
            assert_eq!(data["retryable"], true);
            assert_eq!(
                data["diagnostic"]["code"], code,
                "lost write after {fail_after}"
            );
            let status = call(
                &client,
                "get_workspace_status",
                json!({"workspace_path":fixture.main}),
            )
            .await
            .unwrap();
            assert_eq!(status["workspaces"][0]["health"], "failed");
            assert_eq!(status["workspaces"][0]["diagnostic"], data["diagnostic"]);
            assert_eq!(
                status["workspaces"][0]["servers"][0]["state"],
                "not_started"
            );
            assert_eq!(fixture.events(), [] as [Value; 0]);
            dispatcher.shutdown().await;
            client.cancel().await.unwrap();
            task.await.unwrap();
        }
    }
}

/// Invalid setup replies must retain logfile ENOSPC, including the final barrier.
#[tokio::test]
async fn watchman_setup_response_failures_classify_bounded_logfile() {
    for fail_after in ["clock", "subscribe", "barrier"] {
        for (message, code) in [
            (
                "inotify_add_watch: No space left on device (ENOSPC)",
                "watchman_resource_exhausted",
            ),
            ("generic setup failure", "watchman_unavailable"),
        ] {
            let fixture = Fixture::new(4);
            let backend = fixture.profile.parent().unwrap().join("backend.py");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/watchman_setup_failure.py"),
                &backend,
            )
            .unwrap();
            std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(
                backend.with_extension("json"),
                json!({"fail_after":fail_after,"message":message,"failure":"response"}).to_string(),
            )
            .unwrap();
            let profile = std::fs::read_to_string(&fixture.profile).unwrap();
            std::fs::write(&fixture.profile, format!("{profile}\n[workspace.file_watching]\nbackend='watchman'\ncommand={backend:?}\n")).unwrap();
            let dispatcher = Dispatcher::new(fixture.config.clone()).unwrap();
            let (client, task) = connect(fixture.server(dispatcher.clone())).await;
            let failure = call(&client, "get_hover", hover(&fixture.main))
                .await
                .unwrap_err();
            let rmcp::ServiceError::McpError(failure) = failure else {
                panic!("expected MCP failure")
            };
            let data = failure.data.unwrap();
            assert_eq!(data["code"], "workspace_unavailable");
            assert_eq!(data["retryable"], true);
            assert_eq!(
                data["diagnostic"]["code"], code,
                "invalid reply at {fail_after}"
            );
            let status = call(
                &client,
                "get_workspace_status",
                json!({"workspace_path":fixture.main}),
            )
            .await
            .unwrap();
            assert_eq!(status["workspaces"][0]["health"], "failed");
            assert_eq!(status["workspaces"][0]["diagnostic"], data["diagnostic"]);
            assert_eq!(
                status["workspaces"][0]["servers"][0]["state"],
                "not_started"
            );
            assert_eq!(fixture.events(), [] as [Value; 0]);
            dispatcher.shutdown().await;
            client.cancel().await.unwrap();
            task.await.unwrap();
        }
    }
}
