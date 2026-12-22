import { createMcpHandler, McpServer } from "@modelcontextprotocol/server";
import { registerSearchTool, registerSourceTools } from "fumadocs-core/mcp";
import { version } from "../../package.json";
import { docsLlms } from "./llms";
import { searchServer } from "./search";
import { source } from "./source";

export const mcpHandler = createMcpHandler(() => {
  const mcp = new McpServer({ name: "borril-docs", version });
  registerSourceTools(mcp, source, docsLlms);
  registerSearchTool(mcp, searchServer);
  return mcp;
});
