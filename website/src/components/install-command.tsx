import { Tabs } from "@base-ui/react/tabs";
import { buttonVariants } from "fumadocs-ui/components/ui/button";
import { useCopyButton } from "fumadocs-ui/utils/use-copy-button";
import { Check, Clipboard } from "lucide-react";
import { cn } from "@/lib/cn";
import { siteUrl } from "@/lib/shared";

const script = `curl -fsSL ${siteUrl}/install.sh | sh`;

const options = [
  { name: "curl", command: script, note: "Command line and daemon" },
  {
    name: "uv",
    command: `${script} -s -- --project .`,
    note: "Python SDK, added to your uv project",
  },
  {
    name: "npm",
    command: "npm install borril",
    note: "JavaScript SDK, coming soon",
    soon: true,
  },
];

function CopyButton({ text }: { text: string }) {
  const [copied, onClick] = useCopyButton(() =>
    navigator.clipboard.writeText(text),
  );
  const Icon = copied ? Check : Clipboard;
  return (
    <button
      type="button"
      onClick={onClick}
      aria-label={copied ? "Copied" : "Copy command"}
      className={cn(
        buttonVariants({ variant: "ghost", size: "icon-sm" }),
        "shrink-0 text-fd-muted-foreground",
      )}
    >
      <Icon />
    </button>
  );
}

export function InstallCommand({ className }: { className?: string }) {
  return (
    <Tabs.Root
      defaultValue="curl"
      className={cn(
        "min-w-0 overflow-hidden rounded-xl border bg-fd-card text-start",
        className,
      )}
    >
      <Tabs.List
        aria-label="Install with"
        className="flex border-b px-1 text-fd-muted-foreground"
      >
        {options.map(({ name, soon }) => (
          <Tabs.Tab
            key={name}
            value={name}
            className="group relative inline-flex cursor-pointer items-center gap-2 px-3 py-2 text-sm font-medium transition-colors -outline-offset-2 hover:text-fd-accent-foreground focus-visible:outline-2 focus-visible:outline-fd-ring data-active:text-fd-primary"
          >
            <span className="absolute inset-x-3 bottom-0 h-px group-data-active:bg-fd-primary" />
            {name}
            {soon && (
              <span className="text-xs font-normal text-fd-muted-foreground">
                soon
              </span>
            )}
          </Tabs.Tab>
        ))}
      </Tabs.List>
      {options.map(({ name, command, note, soon }) => (
        <Tabs.Panel key={name} value={name} className="p-4 pe-3">
          <div className="flex min-h-8 items-center gap-3">
            <code
              className={cn(
                "min-w-0 flex-1 overflow-x-auto whitespace-nowrap font-mono text-[0.9375rem] [scrollbar-width:none]",
                soon && "text-fd-muted-foreground",
              )}
            >
              {command}
            </code>
            {!soon && <CopyButton text={command} />}
          </div>
          <p className="mt-1 text-sm text-fd-muted-foreground">{note}</p>
        </Tabs.Panel>
      ))}
    </Tabs.Root>
  );
}
