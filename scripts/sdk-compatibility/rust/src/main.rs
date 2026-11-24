//! Rust MCP SDK compatibility probe.
use std::error::Error;

use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt as _};
use serde_json::{Value, json};

async fn call(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    arguments: Value,
) -> Result<Value, Box<dyn Error>> {
    let result = client
        .call_tool(
            CallToolRequestParams::new(name).with_arguments(arguments.as_object().unwrap().clone()),
        )
        .await?;
    if result.is_error == Some(true) {
        return Err(format!("{name}: {result:?}").into());
    }
    result
        .structured_content
        .ok_or_else(|| format!("{name}: missing structured content").into())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let url = args.next().unwrap();
    let file_path = args.next().unwrap();
    let workspace_path = args.next().unwrap();

    let client = ().serve(StreamableHttpClientTransport::from_uri(url)).await?;
    let protocol = &client.peer_info().unwrap().protocol_version;
    let tools = client.list_all_tools().await?;
    let tool_names: Vec<_> = tools.iter().map(|tool| &tool.name).collect();

    let support = call(&client, "get_tool_support", json!({})).await?;
    let single = call(&client, "get_diagnostics", json!({"file_path": file_path})).await?;
    let batch = call(
        &client,
        "get_diagnostics",
        json!({"file_paths": [file_path]}),
    )
    .await?;
    let status = call(&client, "get_workspace_status", json!({})).await?;
    let selected = call(
        &client,
        "get_workspace_status",
        json!({"workspace_path": workspace_path}),
    )
    .await?;
    println!(
        "{}",
        json!({
            "protocol": protocol,
            "tool_names": tool_names,
            "support": support,
            "single": single,
            "batch": batch,
            "status": status,
            "selected": selected,
        })
    );

    client.cancel().await?;
    Ok(())
}
