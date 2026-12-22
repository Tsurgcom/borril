import { ArrowDown, Minus, Pause, Play, Plus, X } from "lucide-react";
import { type KeyboardEvent, useEffect, useRef, useState } from "react";
import { phoneState } from "@/components/chat-layout";
import { introSeconds } from "@/components/chat-motion";
import { ChatPhone } from "@/components/chat-phone";
import {
  type OpenPhone,
  type StageControls,
  startStage,
} from "@/components/chat-stage";
import { transcripts } from "@/components/chat-transcripts";
import { cn } from "@/lib/cn";

const focusRing =
  "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring";
const quiet = `text-fd-muted-foreground transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground ${focusRing}`;
const control = `inline-flex size-9 items-center justify-center rounded-md ${quiet}`;

const firstPhone: OpenPhone = {
  transcript: 0,
  state: phoneState(0, introSeconds, null),
  scale: 1,
};

export function ChatDemo() {
  const stage = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const phoneNode = useRef<HTMLElement>(null);
  const controls = useRef<StageControls>(null);
  const [phone, setPhone] = useState<OpenPhone | null>(firstPhone);
  const [visit, setVisit] = useState(0);
  const [drawn, setDrawn] = useState(false);
  const [paused, setPaused] = useState(false);
  const [grabbing, setGrabbing] = useState(false);

  useEffect(() => {
    if (!stage.current || !canvas.current) return;
    const started = startStage(stage.current, canvas.current, {
      phone: setPhone,
      opened: () => {
        setVisit((n) => n + 1);
        requestAnimationFrame(() =>
          phoneNode.current?.focus({ preventScroll: true }),
        );
      },
      drawn: (on) => {
        setDrawn(on);
        if (on) setPhone(null);
      },
      grabbing: setGrabbing,
    });
    controls.current = started;
    return () => started.dispose();
  }, []);

  function keyDown(event: KeyboardEvent) {
    const steps: Record<string, () => void> = {
      ArrowLeft: () => controls.current?.pan(120, 0),
      ArrowRight: () => controls.current?.pan(-120, 0),
      ArrowUp: () => controls.current?.pan(0, 120),
      ArrowDown: () => controls.current?.pan(0, -120),
      "+": () => controls.current?.zoom(0.5),
      "=": () => controls.current?.zoom(0.5),
      "-": () => controls.current?.zoom(2),
      Enter: () => controls.current?.openMiddle(),
    };
    const step = steps[event.key];
    if (!step || event.ctrlKey || event.metaKey || event.altKey) return;
    event.preventDefault();
    step();
  }

  function goOn() {
    controls.current?.leave();
    const next = stage.current?.closest("section")?.nextElementSibling;
    if (!(next instanceof HTMLElement)) return;
    const still = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    next.scrollIntoView({ behavior: still ? "auto" : "smooth" });
    next.tabIndex = -1;
    next.classList.add("outline-none");
    next.focus({ preventScroll: true });
  }

  return (
    <div
      ref={stage}
      className="relative mt-14 ml-[calc(50%-50vw)] h-svh w-screen overflow-hidden"
    >
      <p id="chat-globe" className="sr-only">
        Every phone on the globe is a separate chat with its own agent. A shop
        tracks an order, a clinic moves an appointment, someone books a train
        and an engineer rolls back a deploy, all at once and each at a different
        point. Drag or use the arrow keys to move, plus and minus to zoom, and
        Enter to open the chat in the middle.
      </p>
      {/* biome-ignore lint/a11y/noInteractiveElementToNoninteractiveRole: the canvas handles its own keys */}
      <canvas
        ref={canvas}
        role="application"
        aria-label="A globe covered in phones"
        aria-describedby="chat-globe"
        tabIndex={0}
        onKeyDown={keyDown}
        className={cn(
          "absolute inset-0 size-full touch-pan-y select-none transition-opacity duration-300 focus-visible:ring-inset motion-reduce:transition-none",
          focusRing,
          drawn ? "opacity-100" : "pointer-events-none opacity-0",
          grabbing ? "cursor-grabbing" : "cursor-grab",
        )}
      />
      {phone && (
        <div
          key={visit}
          className="absolute top-1/2 left-1/2 transition-opacity duration-150 starting:opacity-0 motion-reduce:transition-none"
          style={{ transform: `translate(-50%, -50%) scale(${phone.scale})` }}
        >
          <ChatPhone
            ref={phoneNode}
            state={phone.state}
            title={transcripts[phone.transcript]?.title ?? ""}
          />
          {drawn && (
            <button
              type="button"
              onClick={() => controls.current?.close()}
              aria-label="Close chat"
              className={cn(
                "absolute top-0 left-full ml-3 inline-flex size-10 items-center justify-center rounded-full border bg-fd-background max-sm:-top-3 max-sm:-right-3 max-sm:left-auto max-sm:ml-0",
                quiet,
              )}
            >
              <X aria-hidden className="size-4" />
            </button>
          )}
        </div>
      )}
      <button
        type="button"
        onClick={goOn}
        className={cn(
          "absolute bottom-4 left-4 inline-flex h-10 items-center sm:left-1/2 sm:-translate-x-1/2 gap-1.5 rounded-lg border bg-fd-background px-3.5 text-sm font-medium",
          quiet,
        )}
      >
        Continue
        <ArrowDown aria-hidden className="size-3.5" />
      </button>
      {drawn && (
        <div className="absolute right-4 bottom-4 flex h-10 items-center rounded-lg border bg-fd-background px-px">
          <button
            type="button"
            aria-label="Zoom in"
            onClick={() => controls.current?.zoom(0.45)}
            className={control}
          >
            <Plus aria-hidden className="size-4" />
          </button>
          <button
            type="button"
            aria-label="Zoom out"
            onClick={() => controls.current?.zoom(2.2)}
            className={control}
          >
            <Minus aria-hidden className="size-4" />
          </button>
          <button
            type="button"
            aria-label={paused ? "Play the chats" : "Pause the chats"}
            onClick={() => {
              controls.current?.pause(!paused);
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
      )}
    </div>
  );
}
