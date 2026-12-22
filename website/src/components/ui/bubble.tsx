import type { ComponentProps } from "react";
import { cn } from "@/lib/cn";

const variants = {
  primary:
    "*:data-[slot=bubble-content]:bg-fd-primary *:data-[slot=bubble-content]:text-fd-primary-foreground",
  muted:
    "*:data-[slot=bubble-content]:border-fd-border *:data-[slot=bubble-content]:bg-fd-secondary *:data-[slot=bubble-content]:text-fd-secondary-foreground",
};

function Bubble({
  variant = "primary",
  align = "start",
  className,
  ...props
}: ComponentProps<"div"> & {
  variant?: keyof typeof variants;
  align?: "start" | "end";
}) {
  return (
    <div
      data-slot="bubble"
      data-variant={variant}
      data-align={align}
      className={cn(
        "group/bubble relative flex w-fit max-w-[85%] min-w-0 flex-col gap-1 group-data-[align=end]/message:self-end data-[align=end]:self-end",
        variants[variant],
        className,
      )}
      {...props}
    />
  );
}

function BubbleContent({ className, ...props }: ComponentProps<"div">) {
  return (
    <div
      data-slot="bubble-content"
      className={cn(
        "w-fit max-w-full min-w-0 overflow-hidden rounded-xl border border-transparent px-3 py-2 leading-[1.4] wrap-break-word group-data-[align=end]/bubble:self-end",
        className,
      )}
      {...props}
    />
  );
}

export { Bubble, BubbleContent };
