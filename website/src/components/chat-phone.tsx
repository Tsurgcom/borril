import {
  ArrowUp,
  Check,
  ChevronLeft,
  Ellipsis,
  LoaderCircle,
} from "lucide-react";
import { type FormEvent, type Ref, useId, useState } from "react";
import type { PhoneState, Shown } from "@/components/chat-layout";
import { orbStyle } from "@/components/chat-orb";
import { transcripts } from "@/components/chat-transcripts";
import { Bubble, BubbleContent } from "@/components/ui/bubble";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
  InputGroupInput,
} from "@/components/ui/input-group";
import { Message, MessageContent } from "@/components/ui/message";
import { cn } from "@/lib/cn";

const maxLength = 280;

function ToolCall({ text, done }: Shown) {
  const Icon = done ? Check : LoaderCircle;
  return (
    <div className="flex h-5 items-center gap-2 px-1">
      <Icon
        aria-label={done ? "Done" : "Running"}
        className={cn(
          "size-4",
          done
            ? "text-fd-primary"
            : "animate-spin text-fd-muted-foreground motion-reduce:animate-none",
        )}
      />
      <code className="font-mono text-[0.8125rem] leading-5 text-fd-muted-foreground">
        {text}
      </code>
    </div>
  );
}

function ChatMessage({ item }: { item: Shown }) {
  const align = item.kind === "user" ? "end" : "start";
  return (
    <Message align={align} style={{ opacity: item.opacity }}>
      <MessageContent>
        {item.kind === "tool" ? (
          <ToolCall {...item} />
        ) : (
          <Bubble
            align={align}
            variant={item.kind === "user" ? "primary" : "muted"}
          >
            <BubbleContent style={{ width: item.width, height: item.height }}>
              {item.text}
              {item.rest && <span className="invisible">{item.rest}</span>}
            </BubbleContent>
          </Bubble>
        )}
      </MessageContent>
    </Message>
  );
}

function finished(state: PhoneState): PhoneState {
  const shown = state.shown.map((item) => ({
    ...item,
    text: item.text + item.rest,
    rest: "",
    done: true,
    opacity: 1,
    height: undefined,
  }));
  return { shown, typing: "", opacity: 1, shift: 0, glow: 0.45 };
}

const round =
  "absolute top-[11px] flex size-10 items-center justify-center rounded-full border bg-fd-background text-fd-secondary-foreground [&_svg]:size-5";

function AppBar({
  transcript,
  pill,
  state,
  onBack,
}: {
  transcript: number;
  pill?: number;
  state: PhoneState;
  onBack?: () => void;
}) {
  return (
    <>
      {onBack ? (
        <button
          type="button"
          aria-label="Back to the globe"
          onClick={onBack}
          className={cn(
            round,
            "left-[11px] outline-none transition-colors hover:bg-fd-accent group-data-tabbing/stage:focus:ring-2 group-data-tabbing/stage:focus:ring-fd-ring",
          )}
        >
          <ChevronLeft aria-hidden />
        </button>
      ) : (
        <div aria-hidden className={cn(round, "left-[11px]")}>
          <ChevronLeft />
        </div>
      )}
      <div
        style={{ opacity: state.opacity }}
        className="pointer-events-none absolute inset-x-0 top-0 h-20 [--shade:var(--color-fd-foreground)] [--shine:var(--color-fd-background)] dark:[--shade:var(--color-fd-background)] dark:[--shine:var(--color-fd-foreground)]"
      >
        <div
          aria-hidden
          style={{ opacity: state.glow }}
          className="absolute top-px left-1/2 size-15 -translate-x-1/2 rounded-full bg-[radial-gradient(circle_30px,color-mix(in_srgb,var(--color-fd-primary)_40%,transparent)_18px,transparent_30px)]"
        />
        <div
          aria-hidden
          style={orbStyle(transcript)}
          className="absolute top-[11px] left-1/2 size-10 -translate-x-1/2 rounded-full"
        />
        <p
          style={{ width: pill }}
          className="absolute top-[45px] left-1/2 -translate-x-1/2 rounded-full border bg-fd-background px-[9px] text-[0.8125rem] leading-5 font-medium whitespace-nowrap text-fd-secondary-foreground"
        >
          {transcripts[transcript]?.agent}
        </p>
      </div>
      <div aria-hidden className={cn(round, "right-[11px]")}>
        <Ellipsis />
      </div>
    </>
  );
}

export function ChatPhone({
  state: live,
  transcript: playing,
  pill: playingPill,
  onBack,
  ref,
}: {
  state: PhoneState;
  transcript: number;
  pill?: number;
  onBack?: () => void;
  ref?: Ref<HTMLElement>;
}) {
  const [draft, setDraft] = useState("");
  const [sent, setSent] = useState<{ id: number; text: string }[]>([]);
  const [held, setHeld] = useState<{
    state: PhoneState;
    transcript: number;
    pill?: number;
  }>();
  const inputId = useId();
  const { state, transcript, pill } = held ?? {
    state: live,
    transcript: playing,
    pill: playingPill,
  };
  const { typing } = state;

  function write(text: string) {
    setDraft(text);
    if (!text) return;
    setHeld((now) => now ?? { state: finished(live), transcript, pill });
  }

  function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const text = draft.trim();
    if (!text) return;
    setSent((list) => [...list, { id: list.length, text }]);
    setDraft("");
  }

  return (
    <section
      ref={ref}
      tabIndex={-1}
      aria-label={transcripts[transcript]?.agent}
      className="relative h-[620px] w-84 overflow-hidden rounded-[2rem] border bg-fd-card text-base text-fd-card-foreground normal-nums outline-none"
    >
      <div
        role="log"
        aria-label="Conversation"
        style={{ opacity: state.opacity }}
        className="absolute inset-x-0 top-[7px] bottom-[51px] flex flex-col justify-end overflow-hidden px-4 pb-3 [mask-image:linear-gradient(to_bottom,transparent_52px,black_96px)]"
      >
        <div
          style={{ transform: `translateY(${state.shift}px)` }}
          className="flex flex-col gap-4 text-[0.9375rem]"
        >
          {state.shown.map((item) => (
            <ChatMessage key={item.id} item={item} />
          ))}
          {sent.map(({ id, text }) => (
            <Message
              key={id}
              align="end"
              className="transition-[opacity,translate] duration-300 ease-out starting:translate-y-1.5 starting:opacity-0 motion-reduce:transition-none"
            >
              <MessageContent>
                <Bubble align="end">
                  <BubbleContent className="whitespace-pre-wrap">
                    {text}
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
      <AppBar
        transcript={transcript}
        pill={pill}
        state={state}
        onBack={onBack}
      />
      <form onSubmit={send} className="absolute inset-x-[11px] bottom-[11px]">
        <label htmlFor={inputId} className="sr-only">
          Message
        </label>
        <InputGroup className="rounded-[20px] ps-1.5 has-[[data-slot=input-group-control]:focus-visible]:ring-0 group-data-tabbing/stage:has-[[data-slot=input-group-control]:focus]:ring-2 group-data-tabbing/stage:ring-fd-ring">
          <InputGroupInput
            id={inputId}
            value={draft}
            maxLength={maxLength}
            autoComplete="off"
            placeholder={typing || "Write a message"}
            onChange={(event) => write(event.target.value)}
            className={cn(
              "rounded-[20px]",
              typing && "placeholder:text-fd-secondary-foreground",
            )}
          />
          <InputGroupAddon className="pr-[3px]">
            <InputGroupButton
              type="submit"
              aria-label="Send message"
              disabled={!draft.trim()}
              className={cn(
                "rounded-full bg-fd-primary text-fd-primary-foreground hover:bg-fd-primary/85 hover:text-fd-primary-foreground focus-visible:ring-0 disabled:opacity-45 group-data-tabbing/stage:focus:ring-2",
                typing && "disabled:opacity-100",
              )}
            >
              <ArrowUp aria-hidden />
            </InputGroupButton>
          </InputGroupAddon>
        </InputGroup>
      </form>
    </section>
  );
}
