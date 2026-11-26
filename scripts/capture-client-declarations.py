#!/usr/bin/env python3
"""Capture actual Codex code-mode MCP declarations through a fresh client.

The output is metadata supplied by the client, not a locally rendered schema.
Use one output directory per candidate and profile. Compare its declarations
with tools/list from the same endpoint before making compatibility claims.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit

REASONING_EFFORT = "medium"


def record_runtime(home, facts):
    # Verify the request from the CLI's own rollout before deleting its private home.
    rollouts = list((home / "sessions").rglob("rollout-*.jsonl"))
    if len(rollouts) != 1:
        raise RuntimeError("Expected one private Codex rollout")
    contexts = []
    with rollouts[0].open(encoding="utf-8") as rollout:
        for line in rollout:
            record = json.loads(line)
            if record.get("type") == "turn_context":
                contexts.append(record["payload"])
            if (
                record.get("type") == "event_msg"
                and record["payload"].get("type") == "model_reroute"
            ):
                facts["model_rerouted"] = True
    if len(contexts) != 1:
        raise RuntimeError("Expected one Codex turn context")
    context = contexts[0]
    facts["effective_model"] = context.get("model")
    facts["effective_reasoning_effort"] = context.get("effort")
    if facts["model_rerouted"]:
        raise RuntimeError("Codex reported a model reroute")
    if facts["effective_model"] != facts["requested_model"]:
        raise RuntimeError("Effective Codex model differs from the requested model")
    if facts["effective_reasoning_effort"] != facts["requested_reasoning_effort"]:
        raise RuntimeError("Effective Codex effort differs from the requested effort")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True, help="candidate MCP HTTP endpoint")
    parser.add_argument(
        "--binary", required=True, type=Path, help="binary serving that endpoint"
    )
    parser.add_argument(
        "--output", required=True, type=Path, help="new private evidence directory"
    )
    parser.add_argument(
        "--auth-file",
        type=Path,
        help="optional Codex authentication file; copied temporarily",
    )
    parser.add_argument("--model", default="gpt-6.1-sol", help="Codex model ID")
    parser.add_argument("--timeout", type=int, default=180)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False, mode=0o700)
    output = args.output.resolve()
    metadata = output / "declarations.json"
    prompt = f"""Capture client-provided MCP metadata only. Do not read repository files,
configuration, authentication, or environment. Do not execute any MCP tool.
Use functions.exec to compute JSON.stringify(ALL_TOOLS.filter(t =>
t.name.includes("lsp")), null, 2), without reconstructing its contents.
Persist the computed string verbatim to {str(metadata)!r} through nested
exec_command. This is your only permitted file write. Shell-quote each argument
with single quotes and replace every embedded apostrophe with '\\'"'"'\\'.
Truncate the output first. Append chunks of at most 2000 Unicode code points
(at most 8000 UTF-8 bytes) using printf '%s'. Check each command's exit_code.
Check that the output file exists and is nonempty, then finish. Never print
metadata as prose or author declarations yourself."""
    (output / "prompt.txt").write_text(prompt)
    config = (
        f'model_reasoning_effort = "{REASONING_EFFORT}"\n'
        """
approval_policy = "never"
[features]
code_mode = true
code_mode_host = true
code_mode_only = true
multi_agent = false
memories = false
apps = false
plugins = false
hooks = false
[mcp_servers.lsp]
url = """ + json.dumps(args.url) + "\n"
    )
    url = urlsplit(args.url)
    facts = {
        "url": urlunsplit(
            (url.scheme, url.netloc.rsplit("@", 1)[-1], url.path, "", "")
        ),
        "binary": str(args.binary.resolve()),
        "binary_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
        "client_version": subprocess.check_output(
            ["codex", "--version"], text=True
        ).strip(),
        "requested_model": args.model,
        "requested_reasoning_effort": REASONING_EFFORT,
        "effective_model": None,
        "effective_reasoning_effort": None,
        "model_rerouted": False,
        "exit_code": None,
        "error": None,
    }
    try:
        with tempfile.TemporaryDirectory(prefix="mcpls-client-") as private:
            home = Path(private)
            (home / "config.toml").write_text(config)
            if args.auth_file:
                shutil.copyfile(args.auth_file, home / "auth.json")
                (home / "auth.json").chmod(0o600)
            environment = dict(os.environ, CODEX_HOME=str(home))
            with (output / "events.jsonl").open("w") as events:
                result = subprocess.run(
                    [
                        "codex",
                        "exec",
                        "--model",
                        args.model,
                        "--skip-git-repo-check",
                        "--ignore-rules",
                        "--json",
                        "--sandbox",
                        "workspace-write",
                        "-C",
                        str(output),
                        prompt,
                    ],
                    env=environment,
                    stdout=events,
                    stderr=subprocess.STDOUT,
                    timeout=args.timeout,
                    check=False,
                )
            facts["exit_code"] = result.returncode
            if result.returncode:
                raise RuntimeError(f"Codex exited with {result.returncode}")
            record_runtime(home, facts)
        if not metadata.is_file():
            raise RuntimeError(
                "Codex produced no declarations.json; inspect events.jsonl"
            )
        declarations = json.loads(metadata.read_text())
        names = [tool["name"] for tool in declarations]
        if not names or len(names) != len(set(names)):
            raise RuntimeError("Missing or duplicate tool declarations")
        if any(not tool.get("description") for tool in declarations):
            raise RuntimeError("A tool has no client declaration")
    except RuntimeError as exc:
        facts["error"] = str(exc)
        raise
    except (
        OSError,
        ValueError,
        KeyError,
        TypeError,
        subprocess.SubprocessError,
    ) as exc:
        facts["error"] = type(exc).__name__
        raise RuntimeError(f"Capture failed ({facts['error']})") from None
    finally:
        (output / "capture.json").write_text(json.dumps(facts, indent=2) + "\n")


if __name__ == "__main__":
    main()
