import { Link } from "@tanstack/react-router";
import { HomeLayout } from "fumadocs-ui/layouts/home";
import { baseOptions } from "@/lib/layout.shared";

export function NotFoundContent() {
  return (
    <div className="flex flex-1 flex-col items-center justify-center px-6 py-24 text-center">
      <p className="font-display text-[clamp(6rem,18vw,11rem)] leading-[0.8] text-fd-primary">
        404
      </p>
      <h1 className="mt-6 font-display text-[clamp(2.25rem,4vw,3.25rem)] leading-none">
        Page not found
      </h1>
      <p className="mt-4 max-w-md text-pretty text-fd-muted-foreground">
        The page you are looking for might have been removed, had its name
        changed, or is temporarily unavailable.
      </p>
      <div className="mt-8 flex flex-wrap items-center justify-center gap-x-6 gap-y-3">
        <Link
          to="/docs"
          className="rounded-sm bg-fd-primary px-4 py-2 font-medium text-fd-primary-foreground hover:opacity-90"
        >
          Browse the docs
        </Link>
        <Link
          to="/"
          className="font-medium text-fd-primary underline decoration-fd-primary/40 underline-offset-4 hover:decoration-current"
        >
          Back to home
        </Link>
      </div>
    </div>
  );
}

export function NotFound() {
  return (
    <HomeLayout {...baseOptions()}>
      <NotFoundContent />
    </HomeLayout>
  );
}
