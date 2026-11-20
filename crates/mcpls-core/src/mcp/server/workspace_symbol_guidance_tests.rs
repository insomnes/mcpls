#[tokio::test]
async fn test_workspace_symbol_guidance_distinguishes_empty_search_causes() {
    use serde_json::{Value, json};

    use crate::test_lsp::{read_framed_message, write_response};

    let mut fixture = support_fixture(
        vec![("rust", "rust", workspace_symbol_test_capabilities())],
        McpConfig::default(),
    );
    let uri = crate::bridge::path_to_uri(&fixture.file)
        .unwrap()
        .to_string();
    let hit = json!({
        "name": "found", "kind": 12,
        "location": {"uri": uri, "range": {
            "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}
        }}
    });
    let cases = [
        (
            Value::Null,
            "function",
            100,
            Some("no_candidates"),
            true,
            false,
        ),
        (
            json!([]),
            "function",
            100,
            Some("no_candidates"),
            true,
            false,
        ),
        (
            json!([hit]),
            "class",
            100,
            Some("filtered_by_kind"),
            false,
            false,
        ),
        (json!([hit]), "function", 0, None, false, true),
        (
            json!([{"name": "range-less", "kind": 12, "location": {"uri": uri}}]),
            "class",
            100,
            None,
            true,
            false,
        ),
    ];
    let responses = cases.iter().map(|case| case.0.clone()).collect::<Vec<_>>();
    let mut fake = fixture.fake_servers.pop().unwrap();
    let responder = tokio::spawn(async move {
        let mut wire = tokio::io::BufReader::new(&mut fake.write_stdout);
        for response in responses {
            let request = read_framed_message(&mut wire).await;
            assert_eq!(request["method"], "workspace/symbol");
            write_response(&mut fake.read_half_stdin, &request["id"], response).await;
        }
    });
    for (_, kind, limit, reason, coverage, truncated) in cases {
        let reply = tools_call_over_the_wire(
            fixture.server.for_new_session(),
            json!({"name": "workspace_symbol_search", "arguments": {
                "query": "found", "kind_filter": kind, "limit": limit
            }}),
        )
        .await;
        let result = &reply["result"]["structuredContent"];
        assert_eq!(result["symbols"], json!([]), "{reply}");
        assert_eq!(result.get("index_coverage").is_some(), coverage);
        assert_eq!(result["truncated"].as_bool().unwrap_or(false), truncated);
        if let Some(reason) = reason {
            assert_eq!(result["guidance"]["reason"], reason);
            let action = result["guidance"]["next_action"].as_str().unwrap();
            assert!(action.contains("qualified query") && action.contains("get_document_outline"));
        } else {
            assert!(result.get("guidance").is_none());
        }
    }
    responder.await.unwrap();
}

#[tokio::test]
async fn test_workspace_symbol_guidance_preserves_partial_hits_and_selected_failure() {
    use serde_json::json;

    use crate::test_lsp::{read_framed_message, write_error_response, write_response};

    let mut fixture = support_fixture(
        vec![
            (
                "ts-worker",
                "typescript",
                workspace_symbol_test_capabilities(),
            ),
            ("rust", "rust", workspace_symbol_test_capabilities()),
        ],
        McpConfig::default(),
    );
    let mut peer = fixture.fake_servers.pop().unwrap();
    let mut ts = fixture.fake_servers.pop().unwrap();
    let uri = crate::bridge::path_to_uri(&fixture.file)
        .unwrap()
        .to_string();
    let ts_responder = tokio::spawn(async move {
        let mut wire = tokio::io::BufReader::new(&mut ts.write_stdout);
        for cause in ["No Project.", "Not a No Project. error", "No Project."] {
            let request = read_framed_message(&mut wire).await;
            assert_eq!(request["method"], "workspace/symbol");
            let message =
                format!("<syntax> TypeScript Server Error (6.0.3)\n{cause}\n    at stack-marker");
            write_error_response(&mut ts.read_half_stdin, &request["id"], 1, &message).await;
        }
    });
    let peer_responder = tokio::spawn(async move {
        let mut wire = tokio::io::BufReader::new(&mut peer.write_stdout);
        let request = read_framed_message(&mut wire).await;
        write_response(
            &mut peer.read_half_stdin,
            &request["id"],
            json!([{"name": "found", "kind": 12, "location": {"uri": uri, "range": {
                "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}
            }}}]),
        )
        .await;
        for _ in 0..2 {
            let request = read_framed_message(&mut wire).await;
            write_error_response(&mut peer.read_half_stdin, &request["id"], 1, "peer failure")
                .await;
        }
    });
    let call = || {
        tools_call_over_the_wire(
            fixture.server.for_new_session(),
            json!({"name": "workspace_symbol_search", "arguments": {"query": "found"}}),
        )
    };
    let partial = call().await;
    let result = &partial["result"]["structuredContent"];
    assert_eq!(result["symbols"][0]["server"], "rust", "{partial}");
    assert_eq!(result["servers"][0]["server"], "ts-worker");
    assert_eq!(result["servers"][0]["outcome"], "failed");
    let guidance = &result["servers"][0]["guidance"];
    assert_eq!(guidance["reason"], "typescript_no_project");
    assert!(result["servers"][1].get("guidance").is_none());

    let unrelated = call().await;
    let error = &unrelated["error"];
    assert_eq!(error["code"], -32603, "{unrelated}");
    assert!(error.get("data").is_none() && unrelated.to_string().contains("Not a No Project."));

    let rejected = call().await;
    let error = &rejected["error"];
    assert_eq!(error["code"], -32603, "{rejected}");
    assert_eq!(error["data"]["server"], "ts-worker");
    assert_eq!(error["data"]["reason"], guidance["reason"]);
    assert_eq!(error["data"]["next_action"], guidance["next_action"]);
    let action = guidance["next_action"].as_str().unwrap();
    assert!(action.contains("get_document_outline") && action.contains("absolute path"));
    assert!(error["message"].as_str().unwrap().contains(action));
    assert!(!rejected.to_string().contains("stack-marker"));
    ts_responder.await.unwrap();
    peer_responder.await.unwrap();
}

fn workspace_symbol_test_capabilities() -> lsp_types::ServerCapabilities {
    lsp_types::ServerCapabilities {
        workspace_symbol_provider: Some(lsp_types::WorkspaceSymbolProvider::Bool(true)),
        ..Default::default()
    }
}
