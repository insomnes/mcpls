// TypeScript MCP SDK compatibility probe. Node runs the .mts file directly.
import { Client, isCallToolResult, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";

const [, , url, filePath, workspacePath] = process.argv;
const transport = new StreamableHTTPClientTransport(new URL(url));
const client = new Client({ name: "mcpls-sdk-compatibility", version: "0.0.0" });

async function call(name: string, args: Record<string, string | string[]>) {
    const result = await client.callTool({ name, arguments: args });
    if (!isCallToolResult(result) || result.isError || result.structuredContent == null) {
        throw new Error(`${name}: ${JSON.stringify(result)}`);
    }
    return result.structuredContent;
}

try {
    await client.connect(transport);
    const { tools } = await client.listTools();
    console.log(JSON.stringify({
        protocol: client.getNegotiatedProtocolVersion(),
        tool_names: tools.map(({ name }) => name),
        support: await call("get_tool_support", {}),
        single: await call("get_diagnostics", { file_path: filePath }),
        batch: await call("get_diagnostics", { file_paths: [filePath] }),
        status: await call("get_workspace_status", {}),
        selected: await call("get_workspace_status", { workspace_path: workspacePath }),
    }));
} finally {
    try {
        await transport.terminateSession();
    } finally {
        await client.close();
    }
}
