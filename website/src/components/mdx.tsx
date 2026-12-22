import { Accordion, Accordions } from "fumadocs-ui/components/accordion";
import {
  CodeBlockTab as BaseCodeBlockTab,
  CodeBlockTabs as BaseCodeBlockTabs,
  CodeBlockTabsTrigger as BaseCodeBlockTabsTrigger,
} from "fumadocs-ui/components/codeblock";
import { File, Files, Folder } from "fumadocs-ui/components/files";
import { Step, Steps } from "fumadocs-ui/components/steps";
import {
  Tabs as BaseTabs,
  Tab,
  type TabsProps,
} from "fumadocs-ui/components/tabs";
import { TypeTable } from "fumadocs-ui/components/type-table";
import defaultMdxComponents from "fumadocs-ui/mdx";
import type { MDXComponents } from "mdx/types";
import type { ComponentProps, ReactNode } from "react";
import { BarChart, LineChart } from "./benchmarks";
import { ArchitectureDiagram } from "./diagrams";
import { Mermaid } from "./mermaid";
import { ModelSetup, ModelSwapText } from "./model-picker";

const languages = new Set(["Python", "TypeScript", "Rust", "CLI"]);

function tabValue<T extends string | undefined>(value: T): T {
  return (value?.toLowerCase().replace(/\s+/g, "-") ?? value) as T;
}

const chartCard = "my-6 rounded-xl border p-5";

function BarChartCard(props: ComponentProps<typeof BarChart>) {
  return <BarChart {...props} className={chartCard} />;
}

function LineChartCard(props: ComponentProps<typeof LineChart>) {
  return <LineChart {...props} className={chartCard} />;
}

function CodeBlockTabs(props: ComponentProps<typeof BaseCodeBlockTabs>) {
  return (
    <BaseCodeBlockTabs
      {...props}
      defaultValue={tabValue(props.defaultValue as string | undefined)}
    />
  );
}

function CodeBlockTabsTrigger(
  props: ComponentProps<typeof BaseCodeBlockTabsTrigger>,
) {
  return (
    <BaseCodeBlockTabsTrigger
      {...props}
      value={tabValue(props.value as string)}
    />
  );
}

function CodeBlockTab(props: ComponentProps<typeof BaseCodeBlockTab>) {
  return (
    <BaseCodeBlockTab {...props} value={tabValue(props.value as string)} />
  );
}

function Tabs(props: TabsProps) {
  const language = props.items?.some((item) => languages.has(item));
  return language ? (
    <BaseTabs groupId="language" persist {...props} />
  ) : (
    <BaseTabs {...props} />
  );
}

function Language({ children }: { only: string; children: ReactNode }) {
  return children;
}

export function getMDXComponents(components?: MDXComponents) {
  return {
    ...defaultMdxComponents,
    Accordion,
    Accordions,
    ArchitectureDiagram,
    BarChart: BarChartCard,
    CodeBlockTab,
    CodeBlockTabs,
    CodeBlockTabsTrigger,
    Language,
    LineChart: LineChartCard,
    Mermaid,
    ModelSetup,
    ModelSwapText,
    File,
    Files,
    Folder,
    Step,
    Steps,
    Tab,
    Tabs,
    TypeTable,
    ...components,
  } satisfies MDXComponents;
}

export const useMDXComponents = getMDXComponents;

declare global {
  type MDXProvidedComponents = ReturnType<typeof getMDXComponents>;
}
