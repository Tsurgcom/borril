import { CodeBlock, Pre } from "fumadocs-ui/components/codeblock";
import { type RenderResult, render } from "pele";
import { type CSSProperties, useId } from "react";
import { siteFontMeasurer } from "./mermaid-metrics";

const columnWidth = 760;
const phoneWidth = 320;
const layoutWidths = [columnWidth, 560, 440, phoneWidth];

function layout(chart: string, id: string, widths: number[]): RenderResult {
  let result: RenderResult | undefined;
  for (const maxWidth of widths) {
    result = render(chart, {
      measurer: siteFontMeasurer,
      autoDirection: true,
      idPrefix: `${id}${maxWidth}`,
      maxWidth,
    });
    if (result.width <= widths[0]) return result;
  }
  return result as RenderResult;
}

const smallestScale = 0.75;

function Diagram({
  result,
  className,
}: {
  result: RenderResult;
  className?: string;
}) {
  return (
    <div
      className={`not-prose flex justify-center-safe overflow-x-auto [&>svg]:shrink-0 [&>svg]:min-w-(--diagram-min) ${className ?? ""}`}
      style={
        {
          "--diagram-min": `${Math.round(result.width * smallestScale)}px`,
        } as CSSProperties
      }
      dangerouslySetInnerHTML={{ __html: result.svg }}
    />
  );
}

export function Mermaid({ chart }: { chart: string }) {
  const id = useId();

  try {
    const wide = layout(chart, id, layoutWidths);
    const narrow = layout(chart, `${id}narrow`, [phoneWidth]);

    if (narrow.width >= wide.width)
      return (
        <figure className="my-6">
          <Diagram result={wide} />
        </figure>
      );

    return (
      <figure className="@container my-6">
        <Diagram className="@max-[600px]:hidden" result={wide} />
        <Diagram className="@min-[600px]:hidden" result={narrow} />
      </figure>
    );
  } catch {
    return (
      <CodeBlock title="Mermaid">
        <Pre>{chart}</Pre>
      </CodeBlock>
    );
  }
}
