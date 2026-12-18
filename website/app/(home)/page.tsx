import { DynamicCodeBlock } from "fumadocs-ui/components/dynamic-codeblock";
import type { Metadata } from "next";
import Link from "next/link";
import { appVersion, githubUrl } from "@/lib/shared";

export const metadata: Metadata = {
  title: { absolute: "Borril: durable agents for your product" },
};

const quickstart = `import asyncio
from borril import Agent, tool


@tool
def order_status(order_id: str) -> str:
    """Look up the shipping status of an order."""
    return "Shipped on 12 December, arriving Friday."


async def main() -> None:
    async with Agent(
        name="support",
        model="anthropic/claude-sonnet-5-5",
        tools=[order_status],
        db="support.db",
    ) as agent:
        session = agent.session("user-42")
        reply = await session.run("Where is order 1182?")
        print(reply.text)


asyncio.run(main())
`;

const capabilities = [
  {
    title: "Turns survive restarts",
    body: "Borril stores every tool call before it runs and fences each commit with a lease. After a crash or a deploy, a turn waiting on a person resumes where it stopped, and no tool call runs twice.",
  },
  {
    title: "Idle agents hibernate",
    body: "Give every user a persistent agent. Agents that are not working drop out of memory and wake on their next message or a scheduled time.",
  },
  {
    title: "People stay in control",
    body: "Permission modes decide which tools run unasked. A call that needs approval suspends the turn until someone answers, minutes or days later.",
  },
  {
    title: "Typed tools in Python and Rust",
    body: "Tools are plain functions. Borril builds each schema from Python type hints or Rust JsonSchema structs, and any provider in the model catalog can run the agent.",
  },
];

export default function HomePage() {
  return (
    <main className="mx-auto w-full max-w-6xl px-6 py-16 md:py-24">
      <section className="grid items-start gap-12 lg:grid-cols-[1fr_1.1fr]">
        <div className="flex flex-col gap-6">
          <p className="font-mono text-xs uppercase tracking-widest text-fd-muted-foreground">
            Borril <span className="text-fd-primary">{appVersion}</span> ·
            Python and Rust
          </p>
          <h1 className="text-4xl font-semibold leading-tight tracking-tight md:text-5xl">
            Durable agents you embed in your own product.
          </h1>
          <p className="max-w-xl text-lg text-fd-muted-foreground">
            Register agents, tools and models in your code. Borril runs each
            turn so it survives restarts, keeps idle agents at zero memory and
            works with any model provider.
          </p>
          <div className="flex flex-wrap gap-3">
            <Link
              href="/docs"
              className="rounded-md bg-fd-primary px-4 py-2 text-sm font-medium text-fd-primary-foreground hover:opacity-90"
            >
              Get started
            </Link>
            <Link
              href="/docs/quickstart"
              className="rounded-md border px-4 py-2 text-sm font-medium hover:bg-fd-accent"
            >
              Quickstart
            </Link>
            <a
              href={githubUrl}
              className="px-2 py-2 text-sm font-medium text-fd-muted-foreground hover:text-fd-foreground"
            >
              GitHub
            </a>
          </div>
        </div>
        <div className="min-w-0">
          <p className="mb-2 font-mono text-xs text-fd-muted-foreground">
            support.py
          </p>
          <DynamicCodeBlock lang="python" code={quickstart} />
        </div>
      </section>

      <section className="mt-20 grid gap-px overflow-hidden rounded-lg border bg-fd-border sm:grid-cols-2">
        {capabilities.map((item) => (
          <div key={item.title} className="bg-fd-background p-6">
            <h2 className="mb-2 font-medium">
              <span className="mr-2 font-mono text-fd-primary">/</span>
              {item.title}
            </h2>
            <p className="text-sm leading-relaxed text-fd-muted-foreground">
              {item.body}
            </p>
          </div>
        ))}
      </section>

      <section className="mt-16 flex flex-col gap-2 border-t pt-8 text-sm text-fd-muted-foreground md:flex-row md:justify-between">
        <p>
          A pure kernel decides every turn. A thin async runtime does the I/O.
          Python hosts talk to the{" "}
          <code className="font-mono text-fd-foreground">borrild</code> daemon.
        </p>
        <Link
          href="/docs/concepts/how-borril-works"
          className="text-fd-primary hover:underline"
        >
          How it works
        </Link>
      </section>
    </main>
  );
}
