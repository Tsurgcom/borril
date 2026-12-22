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
import {
  type ComponentProps,
  type ReactNode,
  useLayoutEffect,
  useRef,
} from "react";
import { languages, parseLanguage } from "@/lib/language";
import { useLanguage, usePickLanguage } from "@/lib/language-choice";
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
  only,
  children,
}: {
  only: string;
  children: ReactNode;
}) {
  const language = useLanguage();
  const pick = usePickLanguage();
  const block = useRef<HTMLDivElement>(null);
  const pickedAt = useRef<number>(undefined);
  const present = languages.filter(({ id }) => only.split(" ").includes(id));
  const shown = present.find(({ id }) => id === language) ?? present[0];

  useLayoutEffect(() => {
    if (pickedAt.current === undefined || !block.current) return;
    const { top } = block.current.getBoundingClientRect();
    window.scrollBy({ top: top - pickedAt.current, behavior: "instant" });
    pickedAt.current = undefined;
  });

  if (present.length === 1 && shown.id === language) return children;
  return (
    <CodeBlockTabs
      ref={block}
      value={shown.id}
      onValueChange={(value) => {
        const picked = parseLanguage(value);
        if (!picked || picked === language) return;
        pickedAt.current = block.current?.getBoundingClientRect().top;
        pick(picked);
      }}
    >
      <CodeBlockTabsList>
        {present.map(({ id, name }) => (
          <CodeBlockTabsTrigger key={id} value={id}>
            {name}
          </CodeBlockTabsTrigger>
        ))}
      </CodeBlockTabsList>
      <CodeBlockTab value={shown.id}>{children}</CodeBlockTab>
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
