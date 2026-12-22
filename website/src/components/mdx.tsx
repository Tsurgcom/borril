import { Accordion, Accordions } from "fumadocs-ui/components/accordion";
import {
  CodeBlockTab,
  CodeBlockTabs,
  CodeBlockTabsList,
  CodeBlockTabsTrigger,
} from "fumadocs-ui/components/codeblock";
import { File, Files, Folder } from "fumadocs-ui/components/files";
import { Step, Steps } from "fumadocs-ui/components/steps";
import { Tab, Tabs } from "fumadocs-ui/components/tabs";
import { TypeTable } from "fumadocs-ui/components/type-table";
import defaultMdxComponents from "fumadocs-ui/mdx";
import type { MDXComponents } from "mdx/types";
import type { ComponentProps, ReactNode } from "react";
import { type Language as LanguageId, languages } from "@/lib/language";
import { useLanguage } from "@/lib/language-choice";
import { BarChart, LineChart } from "./benchmarks";
import { ArchitectureDiagram } from "./diagrams";
import { Mermaid } from "./mermaid";
import { ModelSetup, ModelSwapText } from "./model-picker";

const chartCard = "my-6 rounded-xl border p-5";

function BarChartCard(props: ComponentProps<typeof BarChart>) {
  return <BarChart {...props} className={chartCard} />;
}

function LineChartCard(props: ComponentProps<typeof LineChart>) {
  return <LineChart {...props} className={chartCard} />;
}

function Language({ children }: { only: string; children: ReactNode }) {
  return children;
}

function LanguageCode({
  language,
  children,
}: {
  language: LanguageId;
  children: ReactNode;
}) {
  if (useLanguage() === language) return children;
  return (
    <CodeBlockTabs defaultValue={language}>
      <CodeBlockTabsList>
        <CodeBlockTabsTrigger value={language}>
          {languages.find(({ id }) => id === language)?.name}
        </CodeBlockTabsTrigger>
      </CodeBlockTabsList>
      <CodeBlockTab value={language}>{children}</CodeBlockTab>
    </CodeBlockTabs>
  );
}

export function getMDXComponents(components?: MDXComponents) {
  return {
    ...defaultMdxComponents,
    Accordion,
    Accordions,
    ArchitectureDiagram,
    BarChart: BarChartCard,
    Language,
    LanguageCode,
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
