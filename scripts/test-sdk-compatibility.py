#!/usr/bin/env python3
"""Check four pinned MCP clients against the supplied mcpls HTTP binary."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Mapping
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CLIENTS = ROOT / "scripts/sdk-compatibility"
CORE = ROOT / "crates/mcpls-core"
MARKER = "SDK compatibility fixture"


def prepare_clients(temp):
    python = temp / "python"
    python.mkdir()
    for name in ("pyproject.toml", "uv.lock", "client.py"):
        shutil.copy2(CLIENTS / name, python)
    subprocess.run(
        [
            "uv",
            "--no-config",
            "sync",
            "--locked",
            "--link-mode",
            "copy",
            "--python",
            sys.executable,
        ],
        cwd=python,
        env={**os.environ, "UV_PROJECT_ENVIRONMENT": str(python / ".venv")},
        check=True,
    )

    typescript = temp / "typescript"
    typescript.mkdir()
    for name in ("package.json", "package-lock.json", "client.mts"):
        shutil.copy2(CLIENTS / name, typescript)
    subprocess.run(
        ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
        cwd=typescript,
        check=True,
    )

    go = temp / "go-client"
    subprocess.run(
        ["go", "build", "-mod=readonly", "-o", go, "."],
        cwd=CLIENTS / "go",
        env={**os.environ, "GOWORK": "off"},
        check=True,
    )

    rust_target = ROOT / "target/sdk-compatibility"
    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--manifest-path",
            CLIENTS / "rust/Cargo.toml",
            "--target-dir",
            rust_target,
        ],
        cwd=ROOT,
        check=True,
    )
    return [
        ("Python", "2.3.0", [python / ".venv/bin/python", python / "client.py"]),
        ("TypeScript", "2.4.0", ["node", typescript / "client.mts"]),
        ("Go", "v1.8.0", [go]),
        ("Rust", "3.11.0", [rust_target / "debug/mcpls-sdk-compatibility"]),
    ]


def write_config(temp, workspaces):
    fixture = CORE / "tests/fixtures/dispatcher_lsp.py"

    def quote(path):
        return json.dumps(str(path), ensure_ascii=False)

    profile = temp / "profile.toml"
    profile.write_text(
        f"[[lsp_servers]]\nlanguage_id = 'python'\ncommand = {quote(sys.executable)}\n"
        f"args = [{quote(fixture)}, {quote(temp / 'lsp-events.jsonl')}]\n"
        "file_patterns = ['*.py']\n",
        encoding="utf-8",
    )
    config = "[mcp]\ntool_profile = 'agent'\n[dispatcher]\nenabled = true\n"
    for workspace in workspaces:
        workspace.mkdir(parents=True)
        (workspace / "file.py").write_text("value = 1\n", encoding="utf-8")
        (workspace / "marker").write_text(MARKER, encoding="utf-8")
        (workspace / ".workspace-diagnostics.json").write_text("{}", encoding="utf-8")
        config += (
            f"[[dispatcher.workspaces]]\npath = {quote(workspace)}\n"
            f"profile = {quote(profile)}\n"
        )
    path = temp / "mcpls.toml"
    path.write_text(config, encoding="utf-8")
    return path


def endpoint(process, log):
    deadline = time.monotonic() + 15
    with log.open(encoding="utf-8") as stream:
        while process.poll() is None and time.monotonic() < deadline:
            offset = stream.tell()
            line = stream.readline()
            if not line.endswith("\n"):
                stream.seek(offset)
                time.sleep(0.02)
                continue
            try:
                fields = json.loads(line)["fields"]
            except (ValueError, KeyError):
                continue
            if fields.get("message") == "MCP HTTP transport listening":
                return f"http://{fields['addr']}{fields['path']}"
    raise RuntimeError("mcpls did not open its HTTP listener")


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def check_support(support, names):
    require(support["basis"] == "configured", "expected configured tool support")
    require(support["languages"] == ["python"], "fixture Python language missing")
    require(
        sorted(tool["name"] for tool in support["tools"]) == names,
        "tool support report differs from the dispatcher catalog",
    )


def check_result(language, sdk_version, result, names, workspace):
    require(result["protocol"], "SDK reported no negotiated protocol")
    require(
        sorted(result["tool_names"]) == names,
        "dispatcher tool names differ from the snapshot",
    )
    check_support(result["support"], names)

    def check_report(report):
        require(report["availability"] == "published", f"diagnostic report: {report}")
        require(report["origin"] == "pull", f"diagnostic report: {report}")
        messages = [diagnostic["message"] for diagnostic in report["diagnostics"]]
        require(messages == [f"problem {MARKER}"], f"fixture diagnostics: {messages}")

    check_report(result["single"])
    batch = result["batch"]
    require(
        batch["truncated"] is False and len(batch["results"]) == 1, f"batch: {batch}"
    )
    item = batch["results"][0]
    require(
        [
            item["input_index"],
            item["file_path"],
            item["status"],
            item["truncated"],
            item["omitted_diagnostics"],
        ]
        == [0, str(workspace / "file.py"), "ok", False, 0],
        f"batch item: {item}",
    )
    check_report(item["report"])

    for status in (result["status"], result["selected"]):
        require(status["mode"] == "dispatcher", f"workspace status: {status}")
        require(
            isinstance(status["limits"], Mapping) and status["limits"],
            f"workspace limits: {status['limits']}",
        )
        matching = [
            entry
            for entry in status["workspaces"]
            if entry["workspace_path"] == str(workspace)
        ]
        require(len(matching) == 1, f"fixture workspace status missing: {status}")
        require(
            any(
                server["server"] == "python" and server["state"] == "ready"
                for server in matching[0]["servers"]
            ),
            f"fixture server status: {matching[0]}",
        )
    require(
        len(result["selected"]["workspaces"]) == 1,
        "selected status returned other workspaces",
    )

    summary = {
        "sdk": language,
        "version": sdk_version,
        "protocol": result["protocol"],
        "tools": len(names),
        "support": result["support"]["basis"],
        "diagnostic": f"problem {MARKER}",
        "batch": item["status"],
        "workspace_status": "dispatcher",
    }
    if language == "Python":
        require(
            result["sdk_version"] == sdk_version, "unexpected Python MCP SDK version"
        )
        first = result["first_call"]
        require(
            first["protocol"],
            "Python first-call session reported no negotiated protocol",
        )
        check_support(first["support"], names)
        summary["first_call_protocol"] = first["protocol"]
        summary["diagnostics_schema"] = (
            "accepted single and batch, rejected array and incomplete item"
        )
    print(json.dumps(summary), flush=True)


def run(binary, temp):
    catalog = json.loads(
        (CORE / "src/mcp/tool_surface_agent.json").read_text(encoding="utf-8")
    )
    names = sorted(
        [tool["name"] for tool in catalog]
        + ["get_workspace_status", "open_snapshot", "close_snapshot"]
    )
    clients = prepare_clients(temp)
    workspaces = temp / "workspaces"
    config = write_config(temp, [workspaces / language for language, _, _ in clients])
    log = temp / "mcpls.log"
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("MCPLS_")
    }
    env.update(MCPLS_USAGE="0", XDG_STATE_HOME=str(temp / "state"))
    with (
        log.open("w", encoding="utf-8") as stream,
        subprocess.Popen(
            [
                binary,
                "--config",
                config,
                "--listen",
                "127.0.0.1:0",
                "--http-path",
                "/mcp",
                "--log-json",
            ],
            cwd=temp,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=stream,
            stderr=subprocess.STDOUT,
        ) as process,
    ):
        try:
            url = endpoint(process, log)
            failed = []
            for language, sdk_version, command in clients:
                workspace = workspaces / language
                try:
                    completed = subprocess.run(
                        [*command, url, workspace / "file.py", workspace],
                        cwd=temp,
                        env={
                            **os.environ,
                            "NO_PROXY": "127.0.0.1",
                            "no_proxy": "127.0.0.1",
                        },
                        check=True,
                        stdout=subprocess.PIPE,
                        text=True,
                        timeout=60,
                    )
                    check_result(
                        language,
                        sdk_version,
                        json.loads(completed.stdout),
                        names,
                        workspace,
                    )
                except (
                    AssertionError,
                    KeyError,
                    TypeError,
                    ValueError,
                    subprocess.SubprocessError,
                ) as error:
                    failed.append(language)
                    print(
                        f"{language} {sdk_version}: {error}",
                        file=sys.stderr,
                        flush=True,
                    )
            if failed:
                raise RuntimeError(f"SDK compatibility failed for {', '.join(failed)}")
        except RuntimeError:
            print(log.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
            raise
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="mcpls built with transport-http")
    binary = parser.parse_args().binary.resolve(strict=True)
    with binary.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    version = subprocess.check_output(
        [binary, "--version"], text=True, timeout=10
    ).strip()
    print(
        json.dumps({"binary": str(binary), "sha256": digest, "version": version}),
        flush=True,
    )
    with tempfile.TemporaryDirectory(prefix="mcpls-sdk-compatibility-") as temp:
        run(binary, Path(temp).resolve())


if __name__ == "__main__":
    main()
