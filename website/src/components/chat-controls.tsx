import { ArrowDown, Minus, Pause, Play, Plus } from "lucide-react";
import { useState } from "react";
import type { StageControls } from "@/components/chat-stage";
import { cn } from "@/lib/cn";

const quiet =
  "text-fd-muted-foreground outline-none transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground group-data-tabbing/stage:focus:ring-2 group-data-tabbing/stage:focus:ring-fd-ring";
const control = `inline-flex size-9 items-center justify-center rounded-md ${quiet}`;

export function ContinueButton({ onClick }: { onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "absolute bottom-3 left-4 inline-flex h-10 items-center gap-1.5 rounded-lg border bg-fd-background px-3.5 text-sm font-medium sm:[@media(min-height:50rem)]:left-1/2 sm:[@media(min-height:50rem)]:-translate-x-1/2",
        quiet,
      )}
    >
      Continue
      <ArrowDown aria-hidden className="size-3.5" />
    </button>
  );
}

export function ViewButtons({ stage }: { stage: () => StageControls | null }) {
  const [paused, setPaused] = useState(false);
  return (
    <div className="absolute right-4 bottom-3 flex h-10 items-center rounded-lg border bg-fd-background px-px">
      <button
        type="button"
        aria-label="Zoom in"
        onClick={() => stage()?.zoom(0.45)}
        className={control}
      >
        <Plus aria-hidden className="size-4" />
      </button>
      <button
        type="button"
        aria-label="Zoom out"
        onClick={() => stage()?.zoom(2.2)}
        className={control}
      >
        <Minus aria-hidden className="size-4" />
      </button>
      <button
        type="button"
        aria-label={paused ? "Play the chats" : "Pause the chats"}
        onClick={() => {
          stage()?.pause(!paused);
          setPaused(!paused);
        }}
        className={control}
      >
        {paused ? (
          <Play aria-hidden className="size-3 fill-current" />
        ) : (
          <Pause aria-hidden className="size-3 fill-current" />
        )}
      </button>
    </div>
  );
}
