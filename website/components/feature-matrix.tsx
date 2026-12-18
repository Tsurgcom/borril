import { Check, CircleHelp, Minus, X } from "lucide-react";
import { Fragment, type JSX } from "react";
import {
  featureGroups,
  type Mark,
  moreTools,
  overviewTools,
  tools,
} from "@/lib/comparison";

const marks: Record<
  Mark,
  { label: string; className: string; icon: JSX.Element }
> = {
  yes: {
    label: "Yes",
    className: "bg-fd-primary/15 text-fd-primary",
    icon: <Check className="size-3.5" strokeWidth={3} />,
  },
  no: {
    label: "No",
    className: "bg-red-500/10 text-red-600 dark:text-red-400",
    icon: <X className="size-3.5" strokeWidth={3} />,
  },
  partial: {
    label: "Partly",
    className: "bg-amber-500/15 text-amber-700 dark:text-amber-400",
    icon: <Minus className="size-3.5" strokeWidth={3} />,
  },
  unknown: {
    label: "Not documented",
    className: "bg-fd-muted text-fd-muted-foreground",
    icon: <CircleHelp className="size-3.5" strokeWidth={2.25} />,
  },
  na: {
    label: "Not applicable",
    className: "",
    icon: <span className="text-fd-muted-foreground">—</span>,
  },
};

function MarkIcon({ mark }: { mark: Mark }) {
  const m = marks[mark];
  return (
    <span
      role="img"
      aria-label={m.label}
      title={m.label}
      className={`inline-flex size-6 items-center justify-center rounded-full ${m.className}`}
    >
      {m.icon}
    </span>
  );
}

export function FeatureMatrix({
  only,
  more = false,
}: {
  only?: string[];
  more?: boolean;
}) {
  const keys = only
    ? ["borril", ...only.filter((k) => k !== "borril")]
    : more
      ? moreTools
      : overviewTools;
  const columns = keys.map((k) => {
    const tool = tools[k];
    if (!tool) throw new Error(`unknown tool in FeatureMatrix: ${k}`);
    return tool;
  });
  return (
    <div className="not-prose my-6">
      <div className="max-h-[65svh] overflow-auto border-y print:max-h-none">
        <table
          className={`w-full ${columns.length > 3 ? "min-w-[760px]" : ""} border-collapse text-sm`}
        >
          <thead className="sticky top-0 z-20">
            <tr className="border-b bg-fd-card">
              <th className="sticky start-0 z-10 bg-fd-card p-3 min-w-28 text-start font-medium text-fd-muted-foreground">
                Feature
              </th>
              {columns.map((tool, i) => (
                <th
                  key={tool.name}
                  className={`min-w-24 p-3 text-center align-bottom font-semibold ${
                    i === 0 ? "bg-fd-primary/5 text-fd-primary" : ""
                  }`}
                >
                  {tool.name}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {featureGroups.map((group) => (
              <Fragment key={group.title}>
                <tr className="border-b bg-fd-muted/50">
                  <td
                    colSpan={columns.length + 1}
                    className="px-3 py-2 text-sm font-medium text-fd-muted-foreground"
                  >
                    <span className="sticky start-3">{group.title}</span>
                  </td>
                </tr>
                {group.features.map(([feature, label]) => (
                  <tr key={feature} className="border-b last:border-b-0">
                    <th
                      scope="row"
                      className="sticky start-0 z-10 bg-fd-background px-3 py-2 text-start font-normal"
                    >
                      {label}
                    </th>
                    {columns.map((tool, i) => {
                      const cell = tool.cells[feature];
                      const [mark, note] =
                        typeof cell === "string" ? [cell, undefined] : cell;
                      return (
                        <td
                          key={tool.name}
                          className={`px-2 py-2 text-center align-top ${i === 0 ? "bg-fd-primary/5" : ""}`}
                        >
                          <div className="flex flex-col items-center gap-1">
                            <MarkIcon mark={mark} />
                            {note && (
                              <span className="text-[0.82rem] leading-snug text-fd-muted-foreground">
                                {note}
                              </span>
                            )}
                          </div>
                        </td>
                      );
                    })}
                  </tr>
                ))}
              </Fragment>
            ))}
          </tbody>
        </table>
      </div>
      <div className="mt-3 flex flex-wrap gap-x-5 gap-y-2 text-xs text-fd-muted-foreground">
        {(["yes", "partial", "no", "unknown", "na"] as Mark[]).map((m) => (
          <span key={m} className="inline-flex items-center gap-1.5">
            <MarkIcon mark={m} />
            {m === "unknown"
              ? "Not found in its docs"
              : m === "na"
                ? "Not what the tool is for"
                : marks[m].label}
          </span>
        ))}
      </div>
      <p className="mt-2 text-xs text-fd-muted-foreground">
        Language and operating system rows follow from the SDKs each tool ships.
        Every other mark comes from the tool's own docs, read in December 2026.
      </p>
    </div>
  );
}
