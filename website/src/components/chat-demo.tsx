import {
  ArrowUp,
  Check,
  LoaderCircle,
  Pause,
  Play,
  RotateCcw,
} from "lucide-react";
import {
  type FormEvent,
  Fragment,
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
} from "react";
import {
  ChatField,
  clamp01,
  type Geometry,
  type Palette,
} from "@/components/chat-field";
import { Bubble, BubbleContent } from "@/components/ui/bubble";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
  InputGroupInput,
} from "@/components/ui/input-group";
import { Marker, MarkerContent } from "@/components/ui/marker";
import { Message, MessageContent } from "@/components/ui/message";
import { cn } from "@/lib/cn";

const schedule = [900, 2400, 4000, 6000, 7200];
const finalStep = schedule.length;
const answerAt = schedule[finalStep - 1] ?? 0;
const earlier = [
  {
    ask: "Do you deliver to Ghent?",
    answer: "Yes. Order before 17:00 and it leaves the same day.",
  },
  {
    ask: "Great, I just ordered the walking boots",
    answer: "Thanks! Your order number is 1042.",
  },
];
const maxLength = 280;
const zoomStart = 9800;
const zoomLength = 4600;
const driftStart = zoomStart + 3200;
const driftRamp = 4000;
const driftSpeed = 0.016;
const returnLength = 1100;

const enter =
  "transition-[opacity,translate] duration-500 ease-out starting:translate-y-1.5 starting:opacity-0 motion-reduce:transition-none";

function ease(u: number) {
  return u < 0.5 ? 4 * u * u * u : 1 - (-2 * u + 2) ** 3 / 2;
}

function drift(t: number) {
  const tau = t - driftStart;
  if (tau <= 0) return 0;
  if (tau < driftRamp) return (driftSpeed * tau * tau) / (2 * driftRamp);
  return driftSpeed * (tau - driftRamp / 2);
}

function readPalette(node: HTMLElement): Palette {
  const style = getComputedStyle(node);
  const token = (name: string) =>
    style.getPropertyValue(`--color-fd-${name}`).trim();
  return {
    card: token("card"),
    border: token("border"),
    background: token("background"),
    foreground: token("foreground"),
    muted: token("muted-foreground"),
    primary: token("primary"),
    primaryForeground: token("primary-foreground"),
    secondary: token("secondary"),
  };
}

type Engine = {
  t: number;
  started: boolean;
  visible: boolean;
  held: boolean;
  paused: boolean;
  back: { from: number; pan: number; at: number } | null;
  progress: number;
  pan: number;
  minScale: number;
  last: number;
  frame: number;
};

export function ChatDemo() {
  const [step, setStep] = useState(0);
  const [sent, setSent] = useState<{ id: number; text: string }[]>([]);
  const [draft, setDraft] = useState("");
  const [paused, setPaused] = useState(false);
  const [far, setFar] = useState(false);
  const stage = useRef<HTMLElement>(null);
  const phone = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const kick = useRef<() => void>(() => {});
  const engine = useRef<Engine>({
    t: 0,
    started: false,
    visible: false,
    held: false,
    paused: false,
    back: null,
    progress: 0,
    pan: 0,
    minScale: 0.08,
    last: 0,
    frame: 0,
  });
  const inputId = useId();

  const closeUp = useCallback(() => {
    const e = engine.current;
    e.held = true;
    if (e.progress > 0 && !e.back) {
      e.back = { from: e.progress, pan: e.pan, at: performance.now() };
    }
    kick.current();
  }, []);

  const replay = useCallback(() => {
    const e = engine.current;
    if (e.progress > 0) {
      e.back = { from: e.progress, pan: e.pan, at: performance.now() };
    }
    e.t = e.paused ? answerAt : 0;
    e.held = false;
    e.started = true;
    setSent([]);
    kick.current();
  }, []);

  useEffect(() => {
    const e = engine.current;
    const stageNode = stage.current;
    const phoneNode = phone.current;
    const canvasNode = canvas.current;
    if (!stageNode || !phoneNode || !canvasNode) return;
    const renderer = new ChatField(canvasNode);
    renderer.setPalette(readPalette(canvasNode));

    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
      e.paused = true;
      e.started = true;
      e.t = answerAt;
      setPaused(true);
    }

    const render = () => {
      const scale = Math.exp(e.progress * Math.log(e.minScale));
      phoneNode.style.transform =
        e.progress > 0
          ? `translate3d(${-e.pan * scale}px,0,0) scale(${scale})`
          : "";
      phoneNode.style.boxShadow =
        e.progress > 0
          ? `0 0 0 ${1.5 / scale}px color-mix(in srgb, var(--color-fd-primary) ${Math.round(e.progress * 100)}%, transparent)`
          : "";
      if (e.progress > 0) {
        renderer.draw({ scale, pan: e.pan, reveal: e.progress, time: e.t });
      } else {
        renderer.clear();
      }
      setFar(e.progress > 0.5);
    };

    const measure = () => {
      const box = stageNode.getBoundingClientRect();
      const section = stageNode.closest("section")?.getBoundingClientRect();
      const viewport = document.documentElement.clientWidth;
      const top = -48;
      const bottom = (section ? section.bottom - box.top : box.height) - 1;
      const left = -box.left;
      const height = bottom - top;
      canvasNode.style.left = `${left}px`;
      canvasNode.style.top = `${top}px`;
      canvasNode.style.width = `${viewport}px`;
      canvasNode.style.height = `${height}px`;
      const phoneWidth = phoneNode.offsetWidth;
      const phoneHeight = phoneNode.offsetHeight;
      const geometry: Geometry = {
        width: viewport,
        height,
        cx: phoneNode.offsetLeft + phoneWidth / 2 - left,
        cy: phoneNode.offsetTop + phoneHeight / 2 - top,
        phoneWidth,
        phoneHeight,
      };
      e.minScale = (viewport >= 1024 ? 42 : 34) / phoneWidth;
      renderer.setGeometry(geometry);
      const mono =
        getComputedStyle(document.documentElement)
          .getPropertyValue("--font-mono")
          .trim() || "monospace";
      renderer.setFonts(getComputedStyle(phoneNode).fontFamily, mono);
      render();
    };

    const tick = (now: number) => {
      e.frame = 0;
      const dt = Math.min(now - e.last, 50);
      e.last = now;
      const running = e.started && e.visible && !document.hidden && !e.paused;
      if (running) e.t += dt;
      let next = 0;
      for (const at of schedule) if (e.t >= at) next += 1;
      setStep(next);
      if (e.back) {
        const u = clamp01((now - e.back.at) / returnLength);
        const k = 1 - ease(u);
        e.progress = e.back.from * k;
        e.pan = e.back.pan * k;
        if (u >= 1) e.back = null;
      } else if (e.held) {
        e.progress = 0;
        e.pan = 0;
      } else {
        e.progress = ease(clamp01((e.t - zoomStart) / zoomLength));
        e.pan = drift(e.t) / e.minScale;
      }
      render();
      if (running || e.back) e.frame = requestAnimationFrame(tick);
    };

    kick.current = () => {
      if (e.frame) return;
      e.last = performance.now();
      e.frame = requestAnimationFrame(tick);
    };

    const intersection = new IntersectionObserver(
      ([entry]) => {
        if (!entry) return;
        e.visible = entry.isIntersecting;
        if (entry.intersectionRatio >= 0.3) e.started = true;
        kick.current();
      },
      { threshold: [0, 0.3] },
    );
    intersection.observe(stageNode);

    const resize = new ResizeObserver(measure);
    resize.observe(stageNode);
    window.addEventListener("resize", measure);
    const theme = new MutationObserver(() => {
      renderer.setPalette(readPalette(canvasNode));
      render();
    });
    theme.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["class", "style"],
    });
    const visibility = () => kick.current();
    document.addEventListener("visibilitychange", visibility);
    document.fonts?.ready.then(measure);
    measure();
    kick.current();

    return () => {
      cancelAnimationFrame(e.frame);
      e.frame = 0;
      intersection.disconnect();
      resize.disconnect();
      theme.disconnect();
      window.removeEventListener("resize", measure);
      document.removeEventListener("visibilitychange", visibility);
    };
  }, []);

  function togglePause() {
    const e = engine.current;
    e.paused = !e.paused;
    if (!e.paused) e.started = true;
    setPaused(e.paused);
    kick.current();
  }

  function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const text = draft.trim();
    if (!text) return;
    setSent((messages) => [...messages, { id: Date.now(), text }]);
    setDraft("");
    closeUp();
  }

  const toolDone = step >= 2;
  const restarting = step === 3;
  const before = cn(
    "transition-opacity duration-500 motion-reduce:transition-none",
    restarting && "opacity-35",
  );

  return (
    <figure ref={stage} className="relative mt-14 flex flex-col items-center">
      <figcaption className="sr-only">
        A chat where an agent looks up an order, carries on through a server
        restart and answers. Then the view pulls back to show it among many
        other chats, each with its own agent.
      </figcaption>
      <canvas
        ref={canvas}
        aria-hidden
        onClick={closeUp}
        className={cn(
          "absolute size-0 [mask-image:linear-gradient(to_bottom,transparent,black_5rem,black_calc(100%-5rem),transparent)]",
          far ? "cursor-zoom-in" : "pointer-events-none",
        )}
      />
      <div
        ref={phone}
        onFocusCapture={closeUp}
        className="relative z-10 flex aspect-[9/19] w-full max-w-84 origin-center flex-col overflow-hidden rounded-[2.75rem] border bg-fd-card text-fd-card-foreground"
      >
        <div
          role="log"
          aria-label="Demo conversation"
          className="flex min-h-0 flex-1 flex-col justify-end overflow-hidden px-4 pt-5 pb-4"
        >
          <div className="flex flex-col gap-4 text-[0.9375rem]">
            {earlier.map(({ ask, answer }) => (
              <Fragment key={ask}>
                <Message align="end" className={before}>
                  <MessageContent>
                    <Bubble align="end">
                      <BubbleContent>{ask}</BubbleContent>
                    </Bubble>
                  </MessageContent>
                </Message>
                <Message className={before}>
                  <MessageContent>
                    <Bubble variant="muted">
                      <BubbleContent>{answer}</BubbleContent>
                    </Bubble>
                  </MessageContent>
                </Message>
              </Fragment>
            ))}
            <Message align="end" className={before}>
              <MessageContent>
                <Bubble align="end">
                  <BubbleContent>Where is order 1042?</BubbleContent>
                </Bubble>
              </MessageContent>
            </Message>

            {step >= 1 && (
              <Message className={cn(enter, before)}>
                <MessageContent>
                  <div className="flex items-center gap-2 px-1">
                    {toolDone ? (
                      <Check
                        aria-label="Done"
                        className="size-4 text-fd-primary"
                      />
                    ) : (
                      <LoaderCircle
                        aria-label="Running"
                        className="size-4 animate-spin text-fd-muted-foreground motion-reduce:animate-none"
                      />
                    )}
                    <code className="font-mono text-[0.8125rem] text-fd-muted-foreground">
                      look_up_order
                    </code>
                  </div>
                </MessageContent>
              </Message>
            )}

            {step >= 3 && (
              <Marker variant="separator" className={cn(enter, "py-1")}>
                <MarkerContent>
                  {restarting ? "Server restarting" : "Server restarted"}
                </MarkerContent>
              </Marker>
            )}

            {step >= 5 && (
              <Message className={enter}>
                <MessageContent>
                  <Bubble variant="muted">
                    <BubbleContent>
                      It’s on its way. DHL will deliver it on Thursday.
                    </BubbleContent>
                  </Bubble>
                </MessageContent>
              </Message>
            )}

            {sent.map((message) => (
              <Message key={message.id} align="end" className={enter}>
                <MessageContent>
                  <Bubble align="end">
                    <BubbleContent className="whitespace-pre-wrap">
                      {message.text}
                    </BubbleContent>
                  </Bubble>
                </MessageContent>
              </Message>
            ))}
            {sent.length > 0 && (
              <p className="text-center text-xs text-fd-muted-foreground">
                This demo doesn’t reply
              </p>
            )}
          </div>
        </div>

        <form onSubmit={send} className="px-3 pb-3">
          <label htmlFor={inputId} className="sr-only">
            Message
          </label>
          <InputGroup className="rounded-full ps-1.5">
            <InputGroupInput
              id={inputId}
              value={draft}
              maxLength={maxLength}
              autoComplete="off"
              placeholder="Write a message"
              onChange={(event) => setDraft(event.target.value)}
            />
            <InputGroupAddon>
              <InputGroupButton
                type="submit"
                aria-label="Send message"
                disabled={!draft.trim()}
                className="rounded-full bg-fd-primary text-fd-primary-foreground hover:bg-fd-primary/85 hover:text-fd-primary-foreground"
              >
                <ArrowUp aria-hidden />
              </InputGroupButton>
            </InputGroupAddon>
          </InputGroup>
        </form>
      </div>

      <div className="relative z-10 mt-5 flex items-center gap-1 rounded-lg bg-fd-background p-1">
        <button
          type="button"
          onClick={replay}
          className="inline-flex items-center gap-1.5 rounded-md px-2.5 py-1.5 text-sm font-medium text-fd-muted-foreground transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring"
        >
          <RotateCcw aria-hidden className="size-3.5" />
          Replay
        </button>
        <button
          type="button"
          onClick={togglePause}
          aria-label={paused ? "Play the demo" : "Pause the demo"}
          className="inline-flex size-8 items-center justify-center rounded-md text-fd-muted-foreground transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring"
        >
          {paused ? (
            <Play aria-hidden className="size-3.5" fill="currentColor" />
          ) : (
            <Pause aria-hidden className="size-3.5" fill="currentColor" />
          )}
        </button>
      </div>
    </figure>
  );
}
