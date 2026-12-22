import { ArrowUp, Check, LoaderCircle, RotateCcw } from "lucide-react";
import {
  type FormEvent,
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
} from "react";
import { Bubble, BubbleContent } from "@/components/ui/bubble";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
  InputGroupInput,
} from "@/components/ui/input-group";
import { Marker, MarkerContent } from "@/components/ui/marker";
import {
  Message,
  MessageContent,
  MessageHeader,
} from "@/components/ui/message";
import { cn } from "@/lib/cn";

const schedule = [900, 2400, 4000, 6000, 7200];
const finalStep = schedule.length;
const maxLength = 280;

const enter =
  "transition-[opacity,translate] duration-500 ease-out starting:translate-y-1.5 starting:opacity-0 motion-reduce:transition-none";

export function ChatDemo() {
  const [step, setStep] = useState(0);
  const [sent, setSent] = useState<{ id: number; text: string }[]>([]);
  const [draft, setDraft] = useState("");
  const root = useRef<HTMLElement>(null);
  const scroller = useRef<HTMLDivElement>(null);
  const timers = useRef<number[]>([]);
  const inputId = useId();

  const play = useCallback(() => {
    for (const timer of timers.current) window.clearTimeout(timer);
    setSent([]);
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
      setStep(finalStep);
      return;
    }
    setStep(0);
    timers.current = schedule.map((at, index) =>
      window.setTimeout(() => setStep(index + 1), at),
    );
  }, []);

  useEffect(() => {
    const node = root.current;
    if (!node) return;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (!entry?.isIntersecting) return;
        observer.disconnect();
        play();
      },
      { threshold: 0.4 },
    );
    observer.observe(node);
    return () => {
      observer.disconnect();
      for (const timer of timers.current) window.clearTimeout(timer);
    };
  }, [play]);

  useEffect(() => {
    const node = scroller.current;
    if (node && (step > 0 || sent.length > 0)) {
      node.scrollTo({ top: node.scrollHeight, behavior: "smooth" });
    }
  }, [step, sent]);

  function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const text = draft.trim();
    if (!text) return;
    setSent((messages) => [...messages, { id: Date.now(), text }]);
    setDraft("");
  }

  const toolDone = step >= 2;
  const restarting = step === 3;
  const before = cn(
    "transition-opacity duration-500 motion-reduce:transition-none",
    restarting && "opacity-35",
  );

  return (
    <figure
      ref={root}
      className="flex w-full min-w-0 max-w-160 flex-col overflow-hidden rounded-xl border bg-fd-card text-fd-card-foreground"
    >
      <figcaption className="flex items-center justify-between gap-4 border-b px-4 py-2.5 text-sm text-fd-muted-foreground">
        <span>A restart, mid-turn</span>
        <button
          type="button"
          onClick={play}
          className="inline-flex items-center gap-1.5 rounded-md px-2 py-1 text-sm font-medium transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring"
        >
          <RotateCcw aria-hidden className="size-3.5" />
          Replay
        </button>
      </figcaption>

      <div
        ref={scroller}
        role="log"
        aria-label="Demo conversation"
        className="h-96 overflow-y-auto overscroll-contain px-4 py-5 [scrollbar-width:thin]"
      >
        <div className="flex flex-col gap-4 text-[0.9375rem]">
          <Message align="end" className={before}>
            <MessageContent>
              <MessageHeader>Customer</MessageHeader>
              <Bubble align="end">
                <BubbleContent>Where is order 1042?</BubbleContent>
              </Bubble>
            </MessageContent>
          </Message>

          {step >= 1 && (
            <Message className={cn(enter, before)}>
              <MessageContent>
                <MessageHeader>Agent</MessageHeader>
                <div className="w-full max-w-80 overflow-hidden rounded-xl border bg-fd-background text-sm">
                  <div className="flex items-center gap-2 px-3 py-2">
                    {toolDone ? (
                      <Check aria-hidden className="size-4 text-fd-primary" />
                    ) : (
                      <LoaderCircle
                        aria-hidden
                        className="size-4 animate-spin text-fd-muted-foreground motion-reduce:animate-none"
                      />
                    )}
                    <code className="font-mono text-[0.8125rem]">
                      look_up_order
                    </code>
                    <span className="ml-auto text-xs text-fd-muted-foreground">
                      {toolDone ? "Done" : "Running"}
                    </span>
                  </div>
                  <div
                    className={cn(
                      "grid transition-[grid-template-rows] duration-500 ease-out motion-reduce:transition-none",
                      toolDone ? "grid-rows-[1fr]" : "grid-rows-[0fr]",
                    )}
                  >
                    <div className="overflow-hidden">
                      <p className="border-t px-3 py-2 font-mono text-[0.8125rem] text-fd-muted-foreground">
                        Shipped. Arrives Thursday with DHL.
                      </p>
                    </div>
                  </div>
                </div>
              </MessageContent>
            </Message>
          )}

          {step >= 3 && (
            <Marker variant="separator" className={cn(enter, "py-1")}>
              <MarkerContent className="flex flex-col items-center">
                <span className="font-medium text-fd-foreground">
                  {restarting ? "Server restarting" : "Server restarted"}
                </span>
                <span className="text-xs">
                  {restarting
                    ? "The turn is saved"
                    : "The agent continues where it stopped"}
                </span>
              </MarkerContent>
            </Marker>
          )}

          {step >= 5 && (
            <Message className={enter}>
              <MessageContent>
                <MessageHeader>Agent</MessageHeader>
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
                <MessageHeader>You</MessageHeader>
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
              This is a demo, so nobody will answer. Nothing leaves your
              browser.
            </p>
          )}
        </div>
      </div>

      <form onSubmit={send} className="border-t p-3">
        <label htmlFor={inputId} className="sr-only">
          Message
        </label>
        <InputGroup>
          <InputGroupInput
            id={inputId}
            value={draft}
            maxLength={maxLength}
            autoComplete="off"
            placeholder="Write a message (demo, no replies)"
            onChange={(event) => setDraft(event.target.value)}
          />
          <InputGroupAddon>
            <InputGroupButton
              type="submit"
              aria-label="Send message"
              disabled={!draft.trim()}
              className="bg-fd-primary text-fd-primary-foreground hover:bg-fd-primary/85 hover:text-fd-primary-foreground"
            >
              <ArrowUp aria-hidden />
            </InputGroupButton>
          </InputGroupAddon>
        </InputGroup>
      </form>
    </figure>
  );
}
