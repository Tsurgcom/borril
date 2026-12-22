import type { ReactNode } from "react";

const beforeRestart = [
  { who: "Customer", what: "“Where is order A-1001?”" },
  {
    who: "Model",
    what: (
      <>
        Asks for <code>lookup_order</code>
      </>
    ),
  },
  { who: "Your tool", what: "Finds it: shipped on Tuesday" },
];

function Step({ who, what }: { who: string; what: ReactNode }) {
  return (
    <li className="grid gap-x-4 py-3 sm:grid-cols-[7rem_1fr]">
      <span className="font-semibold">{who}</span>
      <span>{what}</span>
    </li>
  );
}

export function TurnTrace() {
  return (
    <figure className="min-w-0 self-center">
      <figcaption className="mb-3 text-lg font-semibold">
        One turn, with a restart in the middle
      </figcaption>
      <ol>
        {beforeRestart.map((step) => (
          <Step key={step.who} {...step} />
        ))}
        <li className="border-y py-4">
          <span className="font-display text-2xl leading-none">
            Your server restarts
          </span>
          <span className="block text-fd-muted-foreground">
            Borril continues from the last saved step.
          </span>
        </li>
        <Step who="Model" what="“It shipped on Tuesday.”" />
      </ol>
    </figure>
  );
}
