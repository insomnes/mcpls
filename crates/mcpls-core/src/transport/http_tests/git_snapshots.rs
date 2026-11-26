//! Public HTTP regression tests for session-owned Git snapshots.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceError, ServiceExt as _};
use serde_json::{Value, json};

use super::{SocketAddr, raw_http_post, spawn_http_server};
use crate::bridge::{NotificationCache, Translator, WorkspaceRoots};
use crate::config::{McpConfig, ServerConfig, ToolProfile};
use crate::dispatcher::Dispatcher;
use crate::mcp::{McplsServer, SubscriptionRegistry, TOOLS_LIST_TOTAL_BUDGET_BYTES};

type Client = RunningService<RoleClient, ()>;

fn git(root: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn connect(addr: SocketAddr) -> Client {
    ().serve(StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    ))
    .await
    .unwrap()
}

async fn call(client: &Client, name: &str, arguments: Value) -> Result<Value, ServiceError> {
    client
        .peer()
        .call_tool(
            CallToolRequestParams::new(format!("snap_{name}"))
                .with_arguments(arguments.as_object().unwrap().clone()),
        )
        .await
        .map(|result| result.structured_content.unwrap())
}

fn dispatcher(root: &Path, mcp: McpConfig) -> Arc<Dispatcher> {
    let workspace = root.join("repo");
    let profile_path = root.join("profile.toml");
    fs::write(&profile_path, "").unwrap();
    let mut config: ServerConfig = toml::from_str(&format!(
        "[dispatcher]\nenabled=true\nmax_open_snapshots=1\n[[dispatcher.repositories]]\npath={workspace:?}\nprofile={profile_path:?}\n"
    ))
    .unwrap();
    config.mcp = mcp;
    Dispatcher::new(config).unwrap()
}

async fn start(
    root: &Path,
    profile: ToolProfile,
) -> (
    std::sync::Arc<Dispatcher>,
    SocketAddr,
    tokio::task::JoinHandle<Result<(), crate::Error>>,
) {
    let mcp = McpConfig {
        tool_profile: profile,
        tool_prefix: Some("snap".parse().unwrap()),
        ..McpConfig::default()
    };
    let dispatcher = dispatcher(root, mcp.clone());
    dispatcher
        .prepare_snapshot_storage_at(root.join("spool"))
        .await;
    let server = McplsServer::new(
        Arc::new(Translator::new()),
        Arc::new(tokio::sync::Mutex::new(NotificationCache::new())),
        WorkspaceRoots::default(),
        SubscriptionRegistry::new(),
        crate::ProjectConfigStatus::NotIgnored,
        mcp,
    )
    .with_dispatcher(dispatcher.clone());
    let (addr, serving) = spawn_http_server(server, |config| config).await;
    (dispatcher, addr, serving)
}

#[tokio::test]
async fn snapshot_catalog_requires_a_stateful_session() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    for (profile, count) in [(ToolProfile::Agent, 41), (ToolProfile::Full, 44)] {
        let (dispatcher, addr, serving) = start(root, profile).await;
        let client = connect(addr).await;
        let tools = client.peer().list_all_tools().await.unwrap();
        assert_eq!(tools.len(), count);
        let mut unprefixed = tools.clone();
        for tool in &mut unprefixed {
            tool.name = tool.name.strip_prefix("snap_").unwrap().to_owned().into();
        }
        let bytes = serde_json::to_vec(&unprefixed).unwrap().len();
        unprefixed.retain(|tool| !matches!(tool.name.as_ref(), "open_snapshot" | "close_snapshot"));
        let existing_bytes = serde_json::to_vec(&unprefixed).unwrap().len();
        assert!(existing_bytes <= TOOLS_LIST_TOTAL_BUDGET_BYTES);
        assert!(
            bytes.saturating_sub(existing_bytes) <= 2_048,
            "{profile:?} catalog uses {bytes} bytes, with {existing_bytes} for existing tools"
        );
        for (name, arguments) in [
            (
                "snap_open_snapshot",
                json!({"workspace_path":repo, "git_commit":"a".repeat(40)}),
            ),
            ("snap_close_snapshot", json!({"workspace_path":repo})),
        ] {
            let tool = tools.iter().find(|tool| tool.name == name).unwrap();
            let annotations = tool.annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(false));
            assert_eq!(annotations.idempotent_hint, Some(true));
            assert_eq!(tool.input_schema["type"], "object");
            assert_eq!(tool.output_schema.as_ref().unwrap()["type"], "object");
            let headers = format!(
                "Accept: application/json, text/event-stream\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/call\r\nMcp-Name: {name}\r\n"
            );
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":name,"arguments":arguments,
                "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}
            }});
            let response =
                raw_http_post(addr, "/mcp", &headers, request.to_string().as_bytes()).await;
            assert!(response.contains("snapshot_session_required"), "{response}");
        }
        client.cancel().await.unwrap();
        dispatcher.shutdown().await;
        serving.abort();
        let _ = serving.await;
    }
}

#[tokio::test]
async fn closing_one_session_preserves_the_other_snapshot_hold() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let source = repo.join("file.txt");
    fs::write(&source, "committed\n").unwrap();
    fs::write(
        repo.join(".gitattributes"),
        "file.txt filter=sentinel export-ignore\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "fixture"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "other"]);
    let other = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(&source, "dirty\n").unwrap();
    git(&repo, &["config", "filter.sentinel.smudge", "false"]);
    git(&repo, &["config", "filter.sentinel.required", "true"]);
    let index = fs::read(repo.join(".git/index")).unwrap();
    let (dispatcher, addr, serving) = start(root, ToolProfile::Agent).await;
    let (one, two) = tokio::join!(connect(addr), connect(addr));
    let open = json!({"workspace_path":repo,"git_commit":commit});
    let (first, second) = tokio::join!(
        call(&one, "open_snapshot", open.clone()),
        call(&two, "open_snapshot", open.clone())
    );
    let first = first.unwrap();
    assert_eq!(first, second.unwrap());
    assert_eq!(first, call(&one, "open_snapshot", open).await.unwrap());
    let rejected = call(
        &one,
        "open_snapshot",
        json!({"workspace_path":repo,"git_commit":other}),
    )
    .await
    .unwrap_err();
    let ServiceError::McpError(error) = rejected else {
        panic!("expected capacity error, got {rejected}");
    };
    assert_eq!(error.data.unwrap()["code"], "snapshot_capacity");
    assert!(error.message.contains("close_snapshot"));
    let snapshot = PathBuf::from(first["workspace_path"].as_str().unwrap());
    assert_eq!(fs::read(snapshot.join("file.txt")).unwrap(), b"committed\n");
    let listed = git(&repo, &["worktree", "list", "--porcelain", "-z"]);
    assert!(
        listed
            .split('\0')
            .any(|part| part.strip_prefix("worktree ") == snapshot.to_str()),
        "missing {snapshot:?} in {listed:?}"
    );
    let close = json!({"workspace_path":snapshot});
    for _ in 0..2 {
        call(&one, "close_snapshot", close.clone()).await.unwrap();
        assert!(snapshot.is_dir());
    }
    assert!(
        call(&one, "get_workspace_status", close.clone())
            .await
            .is_err()
    );
    call(&two, "get_workspace_status", close.clone())
        .await
        .unwrap();
    let missing = snapshot.join("missing.txt");
    let batch = call(
        &two,
        "get_diagnostics",
        json!({
            "file_paths":[snapshot.join("file.txt"), missing],
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        batch["results"][0]["file_path"],
        json!(snapshot.join("file.txt"))
    );
    assert_eq!(batch["results"][1]["file_path"], json!(missing));
    assert_eq!(batch["results"][1]["status"], "error");
    call(&two, "close_snapshot", close).await.unwrap();
    assert!(!snapshot.exists());
    assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains(snapshot.to_str().unwrap()));
    assert_eq!(fs::read(source).unwrap(), b"dirty\n");
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
    one.cancel().await.unwrap();
    two.cancel().await.unwrap();
    dispatcher.shutdown().await;
    serving.abort();
    let _ = serving.await;
}
