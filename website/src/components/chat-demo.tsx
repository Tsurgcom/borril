import { type KeyboardEvent, useEffect, useRef, useState } from "react";
import { ContinueButton, ViewButtons } from "@/components/chat-controls";
import { phoneState } from "@/components/chat-layout";
import { introSeconds } from "@/components/chat-motion";
import { ChatPhone } from "@/components/chat-phone";
import {
  type OpenPhone,
  type StageControls,
  startStage,
} from "@/components/chat-stage";
import { cn } from "@/lib/cn";

const firstPhone: OpenPhone = {
  transcript: 0,
  state: phoneState(0, introSeconds, null),
};

export function ChatDemo() {
  const stage = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const line = useRef<HTMLParagraphElement>(null);
  const phoneNode = useRef<HTMLElement>(null);
  const controls = useRef<StageControls>(null);
  const [phone, setPhone] = useState<OpenPhone | null>(firstPhone);
  const [visit, setVisit] = useState(0);
  const [plain, setPlain] = useState(false);
  const [drawn, setDrawn] = useState(false);
  const [lineShown, setLineShown] = useState(false);
  const [finished, setFinished] = useState(false);
  const [grabbing, setGrabbing] = useState(false);

  useEffect(() => {
    if (!stage.current || !canvas.current || !line.current) return;
    const nodes = [stage.current, canvas.current, line.current] as const;
    const started = startStage(...nodes, plain, {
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
      line: setLineShown,
      finished: setFinished,
      grabbing: setGrabbing,
      plain: () => {
        setPlain(true);
        setDrawn(false);
        setLineShown(false);
        setFinished(false);
        setPhone(firstPhone);
      },
    });
    controls.current = started;
    return () => started.dispose();
  }, [plain]);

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

  const spot = phone?.spot;

  return (
    <div
      ref={stage}
      className="group/stage relative mt-10 ml-[calc(50%-50vw)] h-[calc(85svh-var(--header))] min-h-112 w-screen scroll-mt-(--header) overflow-hidden [--header:3.5rem] [-webkit-tap-highlight-color:transparent]"
    >
      <p id="chat-globe" className="sr-only">
        Every phone on the globe is a separate chat with its own agent. One
        plans dinners and orders the shopping, one books a weekend away, one
        moves an appointment and one rolls back a deploy, all at once and each
        at a different point. Drag or use the arrow keys to move, plus and minus
        to zoom, and Enter to open the chat in the middle.
      </p>
      {/* biome-ignore lint/a11y/noInteractiveElementToNoninteractiveRole: the canvas handles its own keys */}
      <canvas
        key={plain ? "plain" : "webgl"}
        ref={canvas}
        role="application"
        aria-label="A globe covered in phones"
        aria-describedby="chat-globe"
        tabIndex={0}
        onKeyDown={keyDown}
        className={cn(
          "peer absolute inset-0 size-full touch-pan-y select-none outline-none transition-opacity duration-300 motion-reduce:transition-none",
          drawn ? "opacity-100" : "pointer-events-none opacity-0",
          grabbing ? "cursor-grabbing" : "cursor-grab",
        )}
      />
      <div
        aria-hidden
        className="pointer-events-none absolute top-1 left-1/2 hidden h-1 w-8 -translate-x-1/2 rounded-full bg-fd-primary group-data-tabbing/stage:peer-focus:block"
      />
      <p
        ref={line}
        className={cn(
          "pointer-events-none absolute top-0 left-0 w-min min-w-72 text-[2.5rem] leading-[1.1] font-medium transition-opacity lg:min-w-88 lg:text-5xl",
          lineShown ? "opacity-100 duration-1000" : "opacity-0 duration-250",
        )}
      >
        The harness for every user of{" "}
        <span className="font-display text-[1.3em] leading-[0.7] font-normal text-fd-primary">
          your
        </span>{" "}
        app
      </p>
      {phone && (
        <div
          key={visit}
          className="absolute top-1/2 left-1/2 transition-opacity duration-150 starting:opacity-0 motion-reduce:transition-none"
          style={{
            top: spot?.y,
            left: spot?.x,
            transform: `translate(-50%, -50%) scale(${spot?.scale ?? 1})`,
          }}
        >
          <ChatPhone
            ref={phoneNode}
            state={phone.state}
            transcript={phone.transcript}
            pill={phone.pill}
            onBack={drawn ? () => controls.current?.close() : undefined}
          />
        </div>
      )}
      <ContinueButton onClick={goOn} />
      {drawn && (
        <ViewButtons stage={() => controls.current} finished={finished} />
      )}
    </div>
  );
}
