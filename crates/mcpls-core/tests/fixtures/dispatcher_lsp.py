"""External LSP fixture. Its authored workspace marker controls hover and diagnostics."""
import json
import os
from pathlib import Path
import sys
import time

root = Path.cwd()
events = Path(sys.argv[1])
symbol_file = Path(sys.argv[2]) if len(sys.argv) > 2 else None


def event(kind, **fields):
    with events.open("a") as stream:
        stream.write(json.dumps({"event": kind, "pid": os.getpid(), "cwd": str(root), **fields}) + "\n")


def send(message):
    encoded = json.dumps(message).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(encoded)).encode() + b"\r\n\r\n" + encoded)
    sys.stdout.buffer.flush()


def wait_for_release(gate):
    while gate.exists():
        time.sleep(0.01)


def publish_action_context(params):
    text = params["textDocument"]
    content = text.get("text", params.get("contentChanges", [{}])[0].get("text", ""))
    version = text["version"]
    file = text["uri"].rsplit("/", 1)[-1]
    diagnostic = {
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
        "message": "authored action diagnostic",
        "source": "fixture",
        "code": f"{symbol_file.name}:{file}",
        "data": {"provider": symbol_file.name},
    }
    diagnostics = [] if "clear" in content else [diagnostic, {
        **diagnostic,
        "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}},
        "code": "wrong-range",
    }]
    if "stale" in content:
        version += 1
    send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
        "uri": text["uri"], "version": version, "diagnostics": diagnostics,
    }})


action_context = (root / ".action-context").exists()

event("start")
while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        if line in (b"\r\n", b"\n"):
            break
        key, value = line.decode().split(":", 1)
        headers[key.lower()] = value.strip()
    request = json.loads(sys.stdin.buffer.read(int(headers["content-length"])))
    method = request.get("method")
    params = request.get("params", {})
    event("request", method=method, params=params)
    if method == "exit":
        break
    if method == "textDocument/hover" and (root / ".exit-on-hover").exists():
        (root / ".exit-on-hover").unlink()
        sys.exit(0)
    alias_mode = (root / ".publish-aliases").exists() and params.get("textDocument", {}).get("uri", "").endswith("/file.py")
    if action_context and method in ("textDocument/didOpen", "textDocument/didChange"):
        publish_action_context(params)
    elif method in ("textDocument/didOpen", "textDocument/didChange") and alias_mode:
        publications = [(root / f"alias{i}.py", f"A{i}") for i in range(1, 9)] if method.endswith("didOpen") else [(root / "file.py", "C")] + [(root / f"alias{i}.py", "done" if i == 8 else f"A{i}") for i in range(2, 9)]
        for published, message in publications:
            send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
                "uri": published.as_uri(), "diagnostics": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "severity": 1, "code": message, "message": message, "source": "fixture"}]}})
    elif method == "textDocument/didOpen" and not (root / ".diagnostics.json").exists():
        uri = params["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
            "uri": uri, "diagnostics": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                                        "message": "problem " + (root / "marker").read_text(), "severity": 1}]}})
    if "id" not in request:
        continue
    if method == "initialize":
        event("initialize", params=params)
        wait_for_release(root / ".hold-start")
        if symbol_file:
            wait_for_release(root / f".hold-start-{symbol_file.name}")
        if (root / ".fail-start").exists():
            send({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "authored initialize failure"}})
            continue
        result = {"capabilities": {"hoverProvider": True, "definitionProvider": True, "documentSymbolProvider": True,
                                   "workspaceSymbolProvider": True, "callHierarchyProvider": True, "typeHierarchyProvider": True}}
        if action_context:
            result["capabilities"]["codeActionProvider"] = True
            result["capabilities"]["textDocumentSync"] = 1
        if (root / ".inlay-peer").exists():
            result["capabilities"]["inlayHintProvider"] = {"resolveProvider": True}
        if symbol_file and (root / f".disable-symbols-{symbol_file.name}").exists():
            result["capabilities"].pop("workspaceSymbolProvider")
        if (root / ".publish-aliases").exists():
            result["capabilities"]["textDocumentSync"] = 1
        if (root / ".workspace-diagnostics.json").exists():
            result["capabilities"]["diagnosticProvider"] = {
                "identifier": "fixture", "interFileDependencies": True, "workspaceDiagnostics": True
            }
            result["capabilities"]["positionEncoding"] = "utf-8"
    elif method in ("textDocument/inlayHint", "inlayHint/resolve") and (root / ".inlay-peer").exists():
        peer = root / (root / ".inlay-peer").read_text().strip()
        start = {"line": 0, "character": 0}
        span = {"start": start, "end": {"line": 0, "character": 1}}
        label = [
            {"value": "local", "location": {"uri": (root / "file.py").as_uri(), "range": span}},
            {"value": ": "},
            {"value": "nested", "location": {"uri": peer.as_uri(), "range": span}},
        ]
        hint = {"position": start, "label": label, "kind": 1, "data": "inlay-fixture"}
        result = [hint] if method == "textDocument/inlayHint" else hint
    elif method == "textDocument/definition" and (root / ".definition-target").exists():
        target = root / (root / ".definition-target").read_text().strip()
        result = [{"uri": target.as_uri(), "range": {"start": {"line": 1, "character": 13},
                   "end": {"line": 1, "character": 18}}}]
    elif method == "textDocument/codeAction" and action_context:
        context = params["context"]["diagnostics"]
        result = [{"title": diagnostic["code"], "kind": "quickfix"} for diagnostic in context
                  if diagnostic["data"]["provider"] == symbol_file.name]
    elif method == "textDocument/diagnostic":
        if (root / ".diagnostics-error.json").exists():
            send({"jsonrpc": "2.0", "id": request["id"], "error": {"code": json.loads((root / ".diagnostics-error.json").read_text()), "message": "authored diagnostic failure"}})
            continue
        result = {"kind": "full", "items": [{"range": {"start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 1}},
                    "message": "problem " + (root / "marker").read_text(), "severity": 1}]}
        if (root / ".diagnostics.json").exists():
            result["items"] = json.loads((root / ".diagnostics.json").read_text())
        if (root / ".diagnostics-report.json").exists():
            result = json.loads((root / ".diagnostics-report.json").read_text())
    elif method == "textDocument/hover":
        event("hover")
        wait_for_release(root / ".hold-response")
        result = {"contents": {"kind": "plaintext", "value": (root / "marker").read_text()}}
    elif method == "textDocument/documentSymbol":
        names = ["symbol0", "symbol1", "symbol2"]
        outlines = root / ".outlines.json"
        if outlines.exists():
            names = json.loads(outlines.read_text()).get(params["textDocument"]["uri"], names)
        result = [{"name": name, "kind": 12,
                   "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                   "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}
                  for name in names]
    elif method in ("textDocument/prepareCallHierarchy", "textDocument/prepareTypeHierarchy"):
        result = [{"name": "entry", "kind": 12, "uri": params["textDocument"]["uri"], "data": {"marker": (root / "marker").read_text(), "server_pid": os.getpid()},
                   "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                   "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}]
    elif method in ("callHierarchy/incomingCalls", "callHierarchy/outgoingCalls") and (root / ".call-peer").exists():
        target = root / (root / ".call-peer").read_text().strip()
        key = "from" if method == "callHierarchy/incomingCalls" else "to"
        result = [{key: {**params["item"], "uri": target.as_uri()}, "fromRanges": [params["item"]["range"]]}]
    elif method == "callHierarchy/incomingCalls":
        result = [{"from": params["item"], "fromRanges": [params["item"]["range"]]}]
    elif method == "callHierarchy/outgoingCalls":
        count = int((root / ".outgoing-count").read_text()) if (root / ".outgoing-count").exists() else 1
        result = [{"to": params["item"], "fromRanges": [params["item"]["range"]]} for _ in range(count)]
    elif method in ("typeHierarchy/supertypes", "typeHierarchy/subtypes"):
        result = [params["item"]]
    elif method == "workspace/symbol":
        result = [] if not symbol_file else [{
            "name": symbol_file.name,
            "kind": 12,
            "location": {
                "uri": (root / symbol_file).as_uri(),
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            },
        }]
    elif method == "workspace/diagnostic":
        result = json.loads((root / ".workspace-diagnostics.json").read_text())
    else:
        result = None
    send({"jsonrpc": "2.0", "id": request["id"], "result": result})
