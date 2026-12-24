import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { DynamicCodeBlock } from "fumadocs-ui/components/dynamic-codeblock";
import {
  TabsContent,
  TabsList,
  TabsTrigger,
} from "fumadocs-ui/components/tabs";
import { Tabs } from "fumadocs-ui/components/ui/tabs";
import { HomeLayout } from "fumadocs-ui/layouts/home";
import type { ReactNode } from "react";
import { BenchmarkPanel, LineChart } from "@/components/benchmarks";
import { ChatDemo } from "@/components/chat-demo";
import {
  SessionComparison,
  WorkflowAnimation,
} from "@/components/home-animations";
import { InstallCommand } from "@/components/install-command";
import { Landscape } from "@/components/landscape";
import { languages, parseLanguage } from "@/lib/language";
import { setLanguage, showHere, useLanguage } from "@/lib/language-choice";
import { baseOptions } from "@/lib/layout.shared";
import {
  appName,
  appStage,
  changelogRoute,
  githubUrl,
  siteDescription,
  siteTitle,
  siteUrl,
} from "@/lib/shared";

export const Route = createFileRoute("/")({
  head: () => ({
    meta: [
      { title: siteTitle },
      { name: "description", content: siteDescription },
      { property: "og:title", content: siteTitle },
      { property: "og:description", content: siteDescription },
      { property: "og:url", content: siteUrl },
      { property: "og:site_name", content: appName },
      { property: "og:type", content: "website" },
      { name: "twitter:card", content: "summary_large_image" },
      { name: "twitter:title", content: siteTitle },
      { name: "twitter:description", content: siteDescription },
    ],
  }),
  component: HomePage,
});

const python = `from borril import Agent, tool

@tool
def look_up_order(order_id: str) -> dict:
    """Look up the shipping status of an order."""
    return {"status": "shipped", "carrier": "DHL", "eta": "Thursday"}

agent = Agent(
    name="support",
    model="openai/gpt-6.3-astra",
    db="support.db",
    tools=[look_up_order],
)

if __name__ == "__main__":
    agent.ask("Where is my order 1042?", session="ana", stream=True)`;

const typescript = `import { Agent, s, tool } from "borril";

const lookUpOrder = tool({
  name: "look_up_order",
  description: "Look up the shipping status of an order.",
  params: { order_id: s.string() },
  run: () => ({ status: "shipped", carrier: "DHL", eta: "Thursday" }),
});

const agent = new Agent({
  name: "support",
  model: "openai/gpt-6.3-astra",
  db: "support.db",
  tools: [lookUpOrder],
});

await agent.ask("Where is my order 1042?", { session: "ana", stream: true });`;

const rust = `use borril_runtime::prelude::*;
use serde::Deserialize;

/// Look up the shipping status of an order.
#[derive(Deserialize, JsonSchema)]
struct OrderArgs {
    order_id: String,
}

async fn look_up_order(args: OrderArgs, _cx: ToolCx) -> Result<String, ToolError> {
    Ok(format!("Order {} shipped with DHL, arriving Thursday", args.order_id))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = BorrilRuntime::builder()
        .providers_from_catalog()
        .sqlite_file("support.db")
        .agent(
            AgentDef::new("support")
                .model("openai/gpt-6.3-astra")
                .with_tool(tool_fn("look_up_order", look_up_order)),
        )
        .build()
        .await?;

    let ana = runtime.session("support", "ana");
    println!("{}", ana.run("Where is my order 1042?").await?.text);
    runtime.shutdown().await;
    Ok(())
}`;

const builtIn = [
  {
    title: "Sessions",
    text: "One durable conversation per user key, stored in SQLite or Postgres. Idle sessions hibernate until something wakes them.",
    to: "/docs/concepts/agents-and-sessions",
    link: "Agents and sessions",
  },
  {
    title: "Approvals",
    text: "A tool can ask a person first. The turn waits in the database for minutes or days, across restarts and deploys.",
    to: "/docs/guides/approvals",
    link: "Ask a person",
  },
  {
    title: "Schedules",
    text: "Reminders and repeating tasks start a turn when they are due, even in a session that was hibernating.",
    to: "/docs/guides/schedules",
    link: "Schedule turns",
  },
  {
    title: "Crash recovery",
    text: "Every tool call is saved before it runs. A call a crash cut off is handed to your code, never retried blindly.",
    to: "/docs/concepts/durability",
    link: "Durability",
  },
  {
    title: "Spend caps",
    text: "A limit on what each turn may spend, and in the production profile a daily limit for each user.",
    to: "/docs/guides/production",
    link: "Production limits",
  },
  {
    title: "Permissions",
    text: "Rules by tool and argument, an optional judge model, and an optional sandbox for shell commands.",
    to: "/docs/concepts/permissions",
    link: "Permissions",
  },
];

const footerLinks = [
  {
    title: "Start here",
    links: [
      ["Installation", "/docs/installation"],
      ["Quickstart", "/docs/quickstart"],
      ["Tutorial", "/docs/tutorial"],
      ["How Borril works", "/docs/concepts/how-borril-works"],
    ],
  },
  {
    title: "Reference",
    links: [
      ["Python SDK", "/docs/reference/python"],
      ["TypeScript SDK", "/docs/reference/typescript"],
      ["Rust runtime", "/docs/reference/rust"],
      ["Command line", "/docs/cli"],
      ["Model providers", "/docs/concepts/models"],
    ],
  },
  {
    title: "Project",
    links: [
      ["Source code", githubUrl],
      ["Issues", `${githubUrl}/issues`],
      ["Changelog", changelogRoute],
      ["Releases", `${githubUrl}/releases`],
      ["MIT license", `${githubUrl}/blob/master/LICENSE`],
    ],
  },
];

const heading = `font-display text-[clamp(2.625rem,4vw,3.75rem)] leading-[0.95] text-balance`;
const section = "border-t py-16 md:py-28";
const pair = "grid items-center gap-10 lg:gap-20";
const primary =
  "rounded-md bg-fd-primary px-5 py-2.5 font-medium text-fd-primary-foreground transition-colors hover:bg-fd-primary/80";
const footerLink = "hover:text-fd-primary hover:underline underline-offset-4";
const action =
  "font-medium text-fd-primary underline underline-offset-4 decoration-fd-primary/40 hover:decoration-current";

function DocLink({
  to,
  hash,
  className,
  children,
}: {
  to: string;
  hash?: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    <Link
      to="/docs/$"
      params={{ _splat: to.replace(/^\/docs\/?/, "") }}
      hash={hash}
      className={className}
    >
      {children}
    </Link>
  );
}

function FirstAgent() {
  const language = useLanguage();
  const navigate = useNavigate();
  return (
    <Tabs
      className="my-4 flex flex-col overflow-hidden rounded-xl border bg-fd-secondary"
      value={language}
      onValueChange={(value) => {
        const picked = parseLanguage(value);
        if (!picked) return;
        setLanguage(picked);
        navigate({ to: "/", ...showHere });
      }}
    >
      <TabsList>
        {languages.map(({ id, name }) => (
          <TabsTrigger key={id} value={id}>
            {name}
          </TabsTrigger>
        ))}
      </TabsList>
      <TabsContent value="python">
        <DynamicCodeBlock lang="python" code={python} />
      </TabsContent>
      <TabsContent value="typescript">
        <DynamicCodeBlock lang="ts" code={typescript} />
      </TabsContent>
      <TabsContent value="rust">
        <DynamicCodeBlock lang="rust" code={rust} />
      </TabsContent>
    </Tabs>
  );
}

function HomePage() {
  return (
    <HomeLayout {...baseOptions()}>
      <div className="text-lg tabular-nums">
        <section
          id="top"
          className="relative isolate flex min-h-[85svh] items-center border-b pt-[clamp(2.5rem,4vw,4rem)] pb-[clamp(6rem,9vw,9rem)]"
        >
          <Landscape
            scene="relay"
            className="absolute inset-0 -z-10 -scale-x-100"
          />
          <div className="mx-auto w-full max-w-7xl px-6">
            <div className="grid gap-x-16 gap-y-12 lg:grid-cols-[minmax(0,5fr)_minmax(0,7fr)]">
              <div className="min-w-0">
                <h1 className="-mt-[0.075em] flex items-baseline gap-3 font-display text-[clamp(min(25vw,6rem),11vw,10rem)] leading-[0.7]">
                  Borril
                  <span className="font-(family-name:--font-finlandica) text-[clamp(1.125rem,1.6vw,1.5rem)] font-medium leading-none text-fd-muted-foreground">
                    {appStage}
                  </span>
                </h1>
                <p className="mt-8 text-[clamp(1.75rem,2.5vw,2.2rem)] font-medium leading-[1.15]">
                  <span className="font-display text-[1.3em] leading-[0.7] font-normal text-fd-primary">
                    Durable
                  </span>{" "}
                  agents, embedded in your app
                </p>
                <p className="mt-4 leading-relaxed">
                  Write your tools as ordinary functions. Sessions, approvals,
                  schedules, restarts and spend caps are already handled.
                </p>
                <InstallCommand className="mt-8" />
                <div className="mt-6 flex flex-wrap items-center gap-6">
                  <DocLink to="/docs/quickstart" className={primary}>
                    Quickstart
                  </DocLink>
                  <Link to="/docs" className={action}>
                    Documentation
                  </Link>
                </div>
              </div>
              <div className="min-w-0 self-center">
                <FirstAgent />
              </div>
            </div>
          </div>
        </section>
        <div className="mx-auto w-full max-w-7xl px-6">
          <section className="py-16 md:py-28">
            <div className="mb-12 grid items-end gap-x-20 gap-y-5 lg:grid-cols-2">
              <h2 className={heading}>What you don’t have to build</h2>
              <p className="leading-relaxed">
                Each of these is a project of its own when you write the agent
                loop yourself. In Borril they come with the session.
              </p>
            </div>
            <dl className="grid gap-x-12 gap-y-10 sm:grid-cols-2 lg:grid-cols-3">
              {builtIn.map(({ title, text, to, link }) => (
                <div key={title} className="space-y-3 border-t pt-5">
                  <dt className="font-medium">{title}</dt>
                  <dd className="space-y-3 leading-relaxed text-fd-muted-foreground">
                    <p>{text}</p>
                    <DocLink to={to} className={action}>
                      {link}
                    </DocLink>
                  </dd>
                </div>
              ))}
            </dl>
          </section>
          <section className="border-t pt-16 md:pt-28">
            <div className="grid items-end gap-x-20 gap-y-5 lg:grid-cols-2">
              <h2 className={heading}>What does Borril do?</h2>
              <div className="space-y-5 leading-relaxed">
                <p>
                  Borril runs AI agents directly inside your app. It handles
                  model calls, runs your tools, and checkpoints every step. A
                  restart loses nothing, and a tool call it cut off goes to your
                  code to check instead of running twice.
                </p>
                <DocLink
                  to="/docs/concepts/how-borril-works"
                  className={action}
                >
                  How Borril works
                </DocLink>
              </div>
            </div>
            <ChatDemo />
          </section>
          <section
            className={`${section} grid gap-x-20 gap-y-14 lg:grid-cols-2`}
          >
            <div className="space-y-5 leading-relaxed">
              <h2 className={heading}>Tested without a model</h2>
              <p>
                A scripted provider plays back the model’s replies while your
                real tools, database and approvals run. Tests are fast,
                repeatable and never call a model API.
              </p>
              <DocLink to="/docs/guides/testing" className={action}>
                How to test an agent
              </DocLink>
            </div>
            <div className="space-y-5 leading-relaxed">
              <h2 className={heading}>Known to your coding agent</h2>
              <p>
                Give Claude Code, Codex or Cursor the Borril skill, the docs MCP
                server and llms.txt, and it writes against the current API.
              </p>
              <DocLink to="/docs/ai-agents" className={action}>
                Set up your coding agent
              </DocLink>
            </div>
          </section>
          <section className={`${section} ${pair} lg:grid-cols-[5fr_4fr]`}>
            <div className="space-y-5 leading-relaxed lg:order-last">
              <h2 className={heading}>One runtime, 100 users</h2>
              <p>
                Every user gets an isolated session with its own history. Idle
                sessions hibernate to disk and wake back up as soon as a new
                message arrives.
              </p>
              <DocLink
                to="/docs/concepts/agents-and-sessions"
                className={action}
              >
                How sessions hibernate
              </DocLink>
            </div>
            <SessionComparison />
          </section>
          <section className={`${section} ${pair} lg:grid-cols-[5fr_7fr]`}>
            <div className="space-y-5 leading-relaxed">
              <h2 className={heading}>Light enough for an agent per user</h2>
              <p>
                Because idle sessions cost nothing, one agent for every user
                stays cheap as you grow.
              </p>
              <p>
                The setups differ: only Borril ran its shell commands in a
                sandbox.
              </p>
              <span className="flex flex-wrap gap-x-6 gap-y-2">
                <DocLink to="/docs/benchmarks" hash="method" className={action}>
                  How we measured
                </DocLink>
                <DocLink
                  to="/docs/benchmarks"
                  hash="what-each-harness-provides"
                  className={action}
                >
                  Compare setups
                </DocLink>
              </span>
            </div>
            <BenchmarkPanel>
              <DocLink to="/docs/benchmarks" className={action}>
                See all benchmarks
              </DocLink>
            </BenchmarkPanel>
          </section>
          <section className="pb-16 md:pb-28">
            <div className="mb-10 grid items-end gap-x-20 gap-y-5 lg:grid-cols-2">
              <h2 className={heading}>2,000 agents in 649 MiB</h2>
              <p className="leading-relaxed">
                All 2,000 share a single process and run their shell commands in
                bubblewrap, adding about 0.32 MiB per agent. The other harnesses
                in this chart ran commands without a sandbox, so the setups are
                not equal.{" "}
                <DocLink
                  to="/docs/benchmarks"
                  hash="what-each-harness-provides"
                  className={action}
                >
                  Compare setups
                </DocLink>{" "}
                <DocLink to="/docs/benchmarks/scaling" className={action}>
                  How Borril scales
                </DocLink>
              </p>
            </div>
            <LineChart chart="growth" className="m-0" />
          </section>
          <section className={`${section} ${pair} lg:grid-cols-[4fr_5fr]`}>
            <div className="space-y-5 leading-relaxed">
              <h2 className={heading}>For workflows, too</h2>
              <p>
                An agent can delegate tasks to subagents, run them in parallel,
                and pull their results back together.
              </p>
              <DocLink to="/docs/guides/subagents" className={action}>
                How subagents work
              </DocLink>
            </div>
            <WorkflowAnimation />
          </section>
        </div>
        <Landscape scene="signal" className="h-[clamp(9rem,17vw,19rem)]" />
        <section className="mx-auto w-full max-w-2xl px-6 py-16 text-center md:py-28">
          <h2 className={heading}>Try Borril</h2>
          <InstallCommand className="mt-8" />
          <DocLink
            to="/docs/quickstart"
            className={`mt-6 inline-block ${primary}`}
          >
            Quickstart
          </DocLink>
        </section>
        <footer className="relative isolate border-t pt-[clamp(3rem,6vw,6rem)] pb-[clamp(13rem,24vw,26rem)]">
          <Landscape
            scene="tide"
            className="absolute inset-0 -z-10 opacity-[0.24]"
          />
          <div className="mx-auto grid max-w-7xl grid-cols-2 gap-x-5 gap-y-10 px-6 md:grid-cols-[1.4fr_1fr_1fr_1fr]">
            <div>
              <a
                href="#top"
                className={`font-display block w-fit text-6xl leading-none`}
              >
                Borril
              </a>
              <p className="mt-2 text-base text-fd-muted-foreground">
                {appStage}
              </p>
            </div>
            {footerLinks.map(({ title, links }) => (
              <nav key={title} aria-label={title}>
                <h2 className={`font-display mb-4 text-3xl leading-none`}>
                  {title}
                </h2>
                <ul className="space-y-2 text-base">
                  {links.map(([name, href]) => (
                    <li key={href}>
                      {href.startsWith("/docs") ? (
                        <DocLink to={href} className={footerLink}>
                          {name}
                        </DocLink>
                      ) : href === changelogRoute ? (
                        <Link to={changelogRoute} className={footerLink}>
                          {name}
                        </Link>
                      ) : (
                        <a href={href} className={footerLink}>
                          {name}
                        </a>
                      )}
                    </li>
                  ))}
                </ul>
              </nav>
            ))}
          </div>
          <p className="absolute inset-x-0 bottom-6 text-center text-base">
            made by{" "}
            <a href="https://tsurg.com" className={action}>
              tsurg.com
            </a>
          </p>
        </footer>
      </div>
    </HomeLayout>
  );
}
