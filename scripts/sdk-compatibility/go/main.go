// Go MCP SDK compatibility probe.
package main

import (
	"context"
	"encoding/json"
	"log"
	"os"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func main() {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	url, filePath, workspacePath := os.Args[1], os.Args[2], os.Args[3]
	client := mcp.NewClient(&mcp.Implementation{Name: "mcpls-sdk-compatibility", Version: "0.0.0"}, nil)
	session, err := client.Connect(ctx, &mcp.StreamableClientTransport{Endpoint: url}, nil)
	if err != nil {
		log.Fatal(err)
	}
	defer session.Close()

	var names []string
	for tool, err := range session.Tools(ctx, nil) {
		if err != nil {
			log.Fatal(err)
		}
		names = append(names, tool.Name)
	}

	call := func(name string, args map[string]any) any {
		result, err := session.CallTool(ctx, &mcp.CallToolParams{Name: name, Arguments: args})
		if err != nil {
			log.Fatalf("%s: %v", name, err)
		}
		if result.IsError || result.StructuredContent == nil {
			log.Fatalf("%s: %+v", name, result)
		}
		return result.StructuredContent
	}

	err = json.NewEncoder(os.Stdout).Encode(map[string]any{
		"protocol":   session.InitializeResult().ProtocolVersion,
		"tool_names": names,
		"support":    call("get_tool_support", nil),
		"single":     call("get_diagnostics", map[string]any{"file_path": filePath}),
		"batch":      call("get_diagnostics", map[string]any{"file_paths": []string{filePath}}),
		"status":     call("get_workspace_status", nil),
		"selected":   call("get_workspace_status", map[string]any{"workspace_path": workspacePath}),
	})
	if err != nil {
		log.Fatal(err)
	}
}
