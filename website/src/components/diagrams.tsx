function Junction({ reverse = false }: { reverse?: boolean }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 600 44"
      preserveAspectRatio="none"
      className={`h-[2.7rem] w-full text-fd-primary ${reverse ? "-scale-y-100" : ""}`}
    >
      <path
        d="M147 3 C147 28 300 13 300 42 C300 13 453 28 453 3"
        stroke="currentColor"
        fill="none"
        strokeWidth="1.5"
        strokeDasharray="3 3"
      />
      <g fill="currentColor">
        <circle cx="147" cy="4" r="3" />
        <circle cx="453" cy="4" r="3" />
        <circle cx="300" cy="40" r="3" />
      </g>
    </svg>
  );
}

function Part({ name, children }: { name: string; children: string }) {
  return (
    <div>
      <strong className="block text-[1.1em] font-semibold">{name}</strong>
      <span className="block text-fd-muted-foreground">{children}</span>
    </div>
  );
}

const pair = "grid grid-cols-2 gap-3 text-sm @md:text-base";

export function ArchitectureDiagram() {
  return (
    <figure
      className="not-prose @container my-7 text-center leading-normal wrap-anywhere"
      aria-label="Two ways to connect an application to the Borril runtime"
    >
      <div className={pair}>
        <Part name="Python SDK">Talks to borrild over stdio or a socket</Part>
        <Part name="Rust application">Links the runtime directly</Part>
      </div>
      <Junction />
      <div className="relative border-y border-fd-primary/50 bg-fd-primary/5 px-2 py-4 before:absolute before:inset-0 before:bg-[radial-gradient(var(--color-fd-primary)_0.8px,transparent_1px)] before:bg-size-[4px_4px] before:opacity-10 before:mask-[linear-gradient(90deg,#000,transparent_25%_75%,#000)] @md:before:opacity-30">
        <strong className="mb-1.5 block font-display text-[2rem] leading-none font-normal text-fd-primary">
          Borril runtime
        </strong>
        <span className="block text-fd-muted-foreground">
          The kernel decides each step. The runtime carries it out.
        </span>
      </div>
      <Junction reverse />
      <div className={pair}>
        <Part name="Model provider">Streams replies and tool requests</Part>
        <Part name="SQLite or Postgres">Stores sessions and pending work</Part>
      </div>
    </figure>
  );
}
