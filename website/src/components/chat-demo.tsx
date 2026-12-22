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
import { Message, MessageContent } from "@/components/ui/message";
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
      <div className="flex justify-end px-3 pt-3 text-sm text-fd-muted-foreground">
        <button
          type="button"
          onClick={play}
          className="inline-flex items-center gap-1.5 rounded-md px-2 py-1 text-sm font-medium transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-fd-ring"
        >
          <RotateCcw aria-hidden className="size-3.5" />
          Replay
        </button>
      </div>

      <div
        ref={scroller}
        role="log"
        aria-label="Demo conversation"
        className="h-80 overflow-y-auto overscroll-contain px-4 pt-2 pb-5 [scrollbar-width:thin]"
      >
        <div className="flex flex-col gap-4 text-[0.9375rem]">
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
            placeholder="Write a message"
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
