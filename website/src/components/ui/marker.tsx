import type { ComponentProps } from "react";
import { cn } from "@/lib/cn";

const variants = {
  default: "",
  separator:
    "before:mr-1 before:h-px before:min-w-0 before:flex-1 before:bg-fd-border after:ml-1 after:h-px after:min-w-0 after:flex-1 after:bg-fd-border",
};

function Marker({
  className,
  variant = "default",
  ...props
}: ComponentProps<"div"> & { variant?: keyof typeof variants }) {
  return (
    <div
      data-slot="marker"
      data-variant={variant}
      className={cn(
        "group/marker relative flex min-h-4 w-full items-center gap-2 text-left text-sm text-fd-muted-foreground [&_svg:not([class*='size-'])]:size-4",
        variants[variant],
        className,
      )}
      {...props}
    />
  );
}

function MarkerContent({ className, ...props }: ComponentProps<"span">) {
  return (
    <span
      data-slot="marker-content"
      className={cn(
        "min-w-0 wrap-break-word group-data-[variant=separator]/marker:flex-none group-data-[variant=separator]/marker:text-center",
        className,
      )}
      {...props}
    />
  );
}

export { Marker, MarkerContent };
