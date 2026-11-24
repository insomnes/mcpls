"""Python MCP SDK compatibility probe."""

import asyncio
import json
import sys
from copy import deepcopy
from importlib.metadata import version

from jsonschema.validators import validator_for
from mcp import ClientSession, types
from mcp.client.streamable_http import streamable_http_client


async def call(session, name, arguments):
    result = await session.call_tool(name, arguments=arguments)
    if result.is_error or not isinstance(result.structured_content, dict):
        raise AssertionError(f"{name}: {result}")
    return result.structured_content


async def run(url, file_path, workspace_path):
    # Run the original implicit discovery path in its own uncached session.
    async with (
        streamable_http_client(url) as streams,
        ClientSession(*streams) as session,
    ):
        first_protocol = (await session.initialize()).protocol_version
        first_support = await call(session, "get_tool_support", {})

    async with (
        streamable_http_client(url) as streams,
        ClientSession(*streams) as session,
    ):
        protocol = (await session.initialize()).protocol_version
        page = await session.list_tools()
        tools = page.tools.copy()
        while page.next_cursor is not None:
            page = await session.list_tools(
                params=types.PaginatedRequestParams(cursor=page.next_cursor)
            )
            tools.extend(page.tools)

        support = await call(session, "get_tool_support", {})
        single = await call(session, "get_diagnostics", {"file_path": file_path})
        batch = await call(session, "get_diagnostics", {"file_paths": [file_path]})
        status = await call(session, "get_workspace_status", {})
        selected = await call(
            session, "get_workspace_status", {"workspace_path": workspace_path}
        )

        schema = next(
            tool.output_schema for tool in tools if tool.name == "get_diagnostics"
        )
        validator = validator_for(schema)(schema)
        validator.validate(single)
        validator.validate(batch)
        incomplete = deepcopy(batch)
        del incomplete["results"][0]["report"]
        if validator.is_valid([]) or validator.is_valid(incomplete):
            raise AssertionError(
                "diagnostics schema accepts an array or an incomplete batch entry"
            )

    print(
        json.dumps(
            {
                "sdk_version": version("mcp"),
                "protocol": protocol,
                "tool_names": [tool.name for tool in tools],
                "support": support,
                "single": single,
                "batch": batch,
                "status": status,
                "selected": selected,
                "first_call": {"protocol": first_protocol, "support": first_support},
            }
        )
    )


if __name__ == "__main__":
    asyncio.run(run(*sys.argv[1:]))
