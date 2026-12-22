import { ArrowUp, Check, LoaderCircle } from "lucide-react";
import { type FormEvent, type Ref, useId, useState } from "react";
import type { PhoneState } from "@/components/chat-transcripts";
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
const enter =
  "transition-[opacity,translate] duration-300 ease-out starting:translate-y-1.5 starting:opacity-0 motion-reduce:transition-none";

export function ChatPhone({
  state,
  label,
  sent,
  onSend,
  onFocus,
  ref,
}: {
  state: PhoneState;
  label: string;
  sent: { id: number; text: string }[];
  onSend: (text: string) => void;
  onFocus?: () => void;
  ref?: Ref<HTMLElement>;
}) {
  const [draft, setDraft] = useState("");
  const inputId = useId();
  const scripted = !draft && state.typing;

  function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const text = draft.trim();
    if (!text) return;
    onSend(text);
    setDraft("");
  }

  return (
    <section
      ref={ref}
      tabIndex={-1}
      aria-label={label}
      onFocusCapture={onFocus}
      className="relative h-[709.333px] w-84 overflow-hidden rounded-[2rem] border bg-fd-card text-fd-card-foreground outline-none"
    >
      <div
        role="log"
        aria-label="Conversation"
        style={{ opacity: state.opacity }}
        className="absolute inset-x-0 top-[31px] bottom-[51px] flex flex-col justify-end overflow-hidden px-4 pb-3"
      >
        <div className="flex flex-col gap-4 text-[0.9375rem]">
          {state.shown.map((item) =>
            item.kind === "tool" ? (
              <Message key={`${label}-${item.id}`} className={enter}>
                <MessageContent>
                  <div className="flex h-5 items-center gap-2 px-1">
                    {item.done ? (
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
                    <code className="font-mono text-[0.8125rem] leading-5 text-fd-muted-foreground">
                      {item.text}
                    </code>
                  </div>
                </MessageContent>
              </Message>
            ) : (
              <Message
                key={`${label}-${item.id}`}
                align={item.kind === "user" ? "end" : "start"}
                className={enter}
              >
                <MessageContent>
                  <Bubble
                    align={item.kind === "user" ? "end" : "start"}
                    variant={item.kind === "user" ? "primary" : "muted"}
                  >
                    <BubbleContent>{item.text}</BubbleContent>
                  </Bubble>
                </MessageContent>
              </Message>
            ),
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
            placeholder={scripted ? state.typing : "Write a message"}
            onChange={(event) => setDraft(event.target.value)}
            className={cn(
              scripted && "placeholder:text-fd-secondary-foreground",
            )}
          />
          <InputGroupAddon className="pr-[3px]">
            <InputGroupButton
              type="submit"
              aria-label="Send message"
              disabled={!draft.trim()}
              className={cn(
                "rounded-full bg-fd-primary text-fd-primary-foreground hover:bg-fd-primary/85 hover:text-fd-primary-foreground disabled:opacity-45",
                scripted && "disabled:opacity-100",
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
