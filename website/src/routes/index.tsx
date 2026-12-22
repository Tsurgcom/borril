import handwritten from "@fontsource/nothing-you-could-do/files/nothing-you-could-do-latin-400-normal.woff2?url";
import { createFileRoute, Link } from "@tanstack/react-router";
import { DynamicCodeBlock } from "fumadocs-ui/components/dynamic-codeblock";
import { Tab, Tabs } from "fumadocs-ui/components/tabs";
import { HomeLayout } from "fumadocs-ui/layouts/home";
import type { ReactNode } from "react";
import { FleetMemory } from "@/components/benchmark";
import styles from "@/components/home.module.css";
import {
  FleetAnimation,
  SessionComparison,
  WorkflowAnimation,
} from "@/components/home-animations";
import { baseOptions } from "@/lib/layout.shared";
import {
  appName,
  appVersion,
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
    links: [
      {
        rel: "preload",
        href: handwritten,
        as: "font",
        type: "font/woff2",
        crossOrigin: "anonymous",
      },
    ],
  }),
  component: HomePage,
});

const benchmarkUrl = `${githubUrl}/blob/master/benchmark/results.md`;

const python = `from borril import Agent

agent = Agent(
    name="release",
    model="anthropic/claude-sonnet-5-5",
    db="release.db",
)

if __name__ == "__main__":
    agent.ask(
        "Build 728 failed in the API tests.",
        session="build-728",
        stream=True,
    )`;

const rust = `use borril_runtime::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = BorrilRuntime::builder()
        .providers_from_catalog()
        .sqlite_file("release.db")
        .agent(AgentDef::new("release")
            .model("anthropic/claude-sonnet-5-5"))
        .build().await?;

    let session = runtime.session("release", "build-728");
    let reply = session.run("Build 728 failed in the API tests.").await?;
    println!("{}", reply.text);
    runtime.shutdown().await;
    Ok(())
}`;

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
      ["Releases", `${githubUrl}/releases`],
      ["MIT license", `${githubUrl}/blob/master/LICENSE`],
    ],
  },
];

const heading = `font-display text-[clamp(2.625rem,4vw,3.75rem)] leading-[0.95] text-balance`;
const row =
  "grid items-start gap-8 py-16 md:py-28 lg:grid-cols-[4fr_5fr] lg:gap-20";
const footerLink = "hover:text-fd-primary hover:underline underline-offset-4";
const action =
  "font-medium text-fd-primary underline underline-offset-4 decoration-fd-primary/40 hover:decoration-current";

function DocLink({
  to,
  className,
  children,
}: {
  to: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    <Link
      to="/docs/$"
      params={{ _splat: to.replace(/^\/docs\/?/, "") }}
      className={className}
    >
      {children}
    </Link>
  );
}

function HomePage() {
  return (
    <HomeLayout {...baseOptions()}>
      <div className="text-lg tabular-nums">
        <section id="top" className={styles.hero}>
          <div className="mx-auto max-w-6xl px-6">
            <h1 className="font-display text-[clamp(3.25rem,8vw,6.25rem)] leading-[0.88]">
              The world’s <span className={styles.lightest}>lightest</span>{" "}
              harness
              <span className="block text-fd-muted-foreground">
                (that scales)
              </span>
            </h1>
            <div className="mt-10 grid gap-x-16 gap-y-12 lg:grid-cols-2">
              <div>
                <p className="max-w-xl text-pretty text-xl leading-snug md:text-2xl">
                  Borril runs durable AI agents inside your product, from Python
                  or Rust. A thousand of them, each with a sandboxed shell, fit
                  in 292 MiB.
                </p>
                <p className="mt-4 max-w-xl text-pretty leading-relaxed">
                  Give every user their own agent. When one goes idle, Borril
                  frees its memory and keeps its progress in your database.
                </p>
                <div className="mt-7 flex flex-wrap items-center gap-6">
                  <DocLink
                    to="/docs/quickstart"
                    className="rounded-sm bg-fd-primary px-4 py-2 font-medium text-fd-primary-foreground hover:opacity-90"
                  >
                    Quickstart
                  </DocLink>
                  <Link to="/docs" className={action}>
                    Documentation
                  </Link>
                  <span className="text-base text-fd-muted-foreground">
                    {appVersion}
                  </span>
                </div>
              </div>
              <FleetMemory>
                Peak memory on 2 CPU cores, with every agent running shell
                commands for the same simulated model. Borril also sandboxes
                them.{" "}
                <a href={benchmarkUrl} className={action}>
                  Results and method
                </a>
              </FleetMemory>
            </div>
          </div>
        </section>
        <div className="mx-auto w-full max-w-6xl px-6">
          <section className={row}>
            <div className="space-y-5">
              <h2 className={heading}>What does Borril do?</h2>
              <p className="leading-relaxed">
                Borril runs AI agents inside your application. It sends messages
                to the model, calls your tools when the model requests them and
                feeds the results back until the agent has an answer.
              </p>
              <p className="leading-relaxed">
                A single runtime can do that for many agents at once. Each
                session has its own history in your database, so a long-running
                task can pick up where it left off after a deploy.
              </p>
              <DocLink to="/docs/concepts/how-borril-works" className={action}>
                How Borril works
              </DocLink>
            </div>
            <FleetAnimation />
          </section>
          <section className={`border-t ${row}`}>
            <div className="space-y-5 leading-relaxed">
              <h2 className={heading}>One runtime, 100 users</h2>
              <p>
                A team of 100 engineers can share one agent runtime. Each
                engineer has a separate session with its own history.
              </p>
              <p>
                With an always-on sandbox per engineer, all 100 environments
                take up memory overnight. Borril lets idle sessions hibernate.
                Their state stays in the database and the runtime releases their
                memory.
              </p>
              <p>
                Sessions keep conversations separate. A tool that runs untrusted
                code can still use a sandbox for isolation.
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
          <section className={`border-t ${row}`}>
            <div className="space-y-5 leading-relaxed">
              <h2 className={heading}>For workflows, too</h2>
              <p>
                The same agents can run as part of an automated workflow. A
                build finishing can start a release review, for instance.
              </p>
              <p>
                One agent reviews the code changes, another reads the test
                results and a third checks dependencies. They work in parallel,
                then a lead agent combines their findings into a single report.
              </p>
              <DocLink to="/docs/guides/subagents" className={action}>
                Delegate work to subagents
              </DocLink>
            </div>
            <WorkflowAnimation />
          </section>
          <section className={`border-t ${row}`}>
            <div className="space-y-5">
              <h2 className={heading}>Resume a conversation</h2>
              <p className="leading-relaxed text-fd-muted-foreground">
                Run this example with your provider key set. Then restart it
                with the same database and session key, and change the message
                to “Which tests failed?”
              </p>
              <p className="leading-relaxed text-fd-muted-foreground">
                The agent can answer from the conversation Borril saved in
                SQLite.
              </p>
              <DocLink className={action} to="/docs/quickstart">
                Follow the quickstart
              </DocLink>
            </div>
            <div className="min-w-0">
              <Tabs items={["Python", "Rust"]}>
                <Tab value="Python">
                  <DynamicCodeBlock lang="python" code={python} />
                </Tab>
                <Tab value="Rust">
                  <DynamicCodeBlock lang="rust" code={rust} />
                </Tab>
              </Tabs>
            </div>
          </section>
        </div>
        <div className={styles.signal} aria-hidden="true" />
        <div className="mx-auto w-full max-w-6xl px-6">
          <section className={row}>
            <h2 className={heading}>What wakes an agent?</h2>
            <div className="space-y-5 leading-relaxed">
              <p>
                A new message resumes the conversation. An{" "}
                <DocLink to="/docs/guides/approvals" className={action}>
                  approval
                </DocLink>{" "}
                lets a waiting tool call proceed, even if the process that
                requested it has stopped.
              </p>
              <p>
                A{" "}
                <DocLink to="/docs/guides/schedules" className={action}>
                  scheduled wake
                </DocLink>{" "}
                starts a turn at a time your app or the agent chose. Borril
                stores the schedule alongside the session, so there’s no need to
                keep a timer running for each user.
              </p>
            </div>
          </section>
          <section className={`border-t ${row}`}>
            <div className="space-y-5">
              <h2 className={heading}>Run it locally</h2>
              <p className="leading-relaxed text-fd-muted-foreground">
                Save the Python example as <code>release.py</code>. Use the
                Borril CLI to check your setup, chat with the agent and inspect
                its database.
              </p>
              <DocLink to="/docs/cli" className={action}>
                Explore the CLI
              </DocLink>
            </div>
            <div className="min-w-0">
              <DynamicCodeBlock
                lang="sh"
                code={`borril doctor
borril repl release.py
borril agents list release.py`}
              />
            </div>
          </section>
        </div>
        <footer className={styles.footer}>
          <div className="mx-auto grid max-w-6xl grid-cols-2 gap-x-5 gap-y-10 px-6 md:grid-cols-[1.4fr_1fr_1fr_1fr]">
            <div>
              <a
                href="#top"
                className={`font-display block w-fit text-6xl leading-none`}
              >
                Borril
              </a>
              <p className="mt-2 text-base text-fd-muted-foreground">
                {appVersion}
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
        </footer>
      </div>
    </HomeLayout>
  );
}
