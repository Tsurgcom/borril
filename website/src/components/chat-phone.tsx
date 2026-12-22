import { ArrowUp, Check, LoaderCircle } from "lucide-react";
import { type FormEvent, type Ref, useId, useState } from "react";
import type { PhoneState, Shown } from "@/components/chat-layout";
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
  return { shown, typing: "", opacity: 1, shift: 0 };
}

export function ChatPhone({
  state: live,
  title,
  ref,
}: {
  state: PhoneState;
  title: string;
  ref?: Ref<HTMLElement>;
}) {
  const [draft, setDraft] = useState("");
  const [sent, setSent] = useState<{ id: number; text: string }[]>([]);
  const [held, setHeld] = useState<{ state: PhoneState; title: string }>();
  const inputId = useId();
  const state = held?.state ?? live;
  const { typing } = state;

  function write(text: string) {
    setDraft(text);
    if (text) setHeld((now) => now ?? { state: finished(live), title });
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
      aria-label={held?.title ?? title}
      className="relative h-[710px] w-84 overflow-hidden rounded-[2rem] border bg-fd-card text-base text-fd-card-foreground normal-nums outline-none"
    >
      <div
        role="log"
        aria-label="Conversation"
        style={{ opacity: state.opacity }}
        className="absolute inset-x-0 top-[7px] bottom-[51px] flex flex-col justify-end overflow-hidden px-4 pb-3 [mask-image:linear-gradient(to_bottom,transparent,black_2.5rem)]"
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
      <form onSubmit={send} className="absolute inset-x-[11px] bottom-[11px]">
        <label htmlFor={inputId} className="sr-only">
          Message
        </label>
        <InputGroup className="rounded-[20px] ps-1.5">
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
                "rounded-full bg-fd-primary text-fd-primary-foreground hover:bg-fd-primary/85 hover:text-fd-primary-foreground disabled:opacity-45",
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
