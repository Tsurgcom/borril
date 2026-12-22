import { createMcpHandler, McpServer } from "@modelcontextprotocol/server";
import { z } from "zod";
import { version } from "../../package.json";
import {
  languageParam,
  languages,
  parseLanguage,
  splitLanguage,
} from "./language";
import { docsLlms } from "./llms";
import { searchServer } from "./search";
import { siteUrl } from "./shared";

const language = z
  .enum(languages.map(({ id }) => id))
  .optional()
  .describe("Return only this language. Without it, you get all of them.");

function textResult(text: string) {
  return { content: [{ type: "text" as const, text }] };
}

export const mcpHandler = createMcpHandler(() => {
  const mcp = new McpServer({ name: "borril-docs", version });
  mcp.registerTool(
    "list_pages",
    {
      title: "List Pages",
      description: "List all docs pages with their pathnames (URLs)",
      inputSchema: z.object({ language }),
    },
    async ({ language }) => textResult(await docsLlms(language).index()),
  );
  mcp.registerTool(
    "get_page",
    {
      title: "Get Page",
      description:
        "Get the Markdown content of a docs page by its pathname (URL)",
      inputSchema: z.object({ url: z.string(), language }),
    },
    async ({ url, language }) => {
      const link = new URL(url, siteUrl);
      const { language: prefix, pathname } = splitLanguage(link.pathname);
      const linked =
        prefix ?? parseLanguage(link.searchParams.get(languageParam));
      const page = await docsLlms(language ?? linked).serve(
        `${pathname.replace(/\/$|\.md$/, "")}.md`,
      );
      return page
        ? textResult(await page.text())
        : { ...textResult(`page not found: ${url}`), isError: true };
    },
  );
  mcp.registerTool(
    "search",
    {
      title: "Search Docs",
      description: "Search docs pages with a query",
      inputSchema: z.object({ query: z.string(), language }),
    },
    async ({ query, language }) =>
      textResult(JSON.stringify(await searchServer(language).search(query))),
  );
  return mcp;
});
