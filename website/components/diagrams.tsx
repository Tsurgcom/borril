import styles from "./flow.module.css";

function Junction({ reverse = false }: { reverse?: boolean }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 600 44"
      preserveAspectRatio="none"
      style={{ transform: reverse ? "scaleY(-1)" : undefined }}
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

export function ArchitectureDiagram() {
  return (
    <figure
      className={`not-prose ${styles.architecture}`}
      aria-label="Two ways to connect an application to the Borril runtime"
    >
      <div className={styles.pair}>
        <div>
          <strong>Python SDK</strong>
          <span>Talks to borrild over stdio or a socket</span>
        </div>
        <div>
          <strong>Rust application</strong>
          <span>Links the runtime directly</span>
        </div>
      </div>
      <Junction />
      <div className={styles.core}>
        <strong>Borril runtime</strong>
        <span>The kernel decides each step. The runtime carries it out.</span>
      </div>
      <Junction reverse />
      <div className={styles.pair}>
        <div>
          <strong>Model provider</strong>
          <span>Streams replies and tool requests</span>
        </div>
        <div>
          <strong>SQLite or Postgres</strong>
          <span>Stores sessions and pending work</span>
        </div>
      </div>
    </figure>
  );
}

export function SessionLifecycleDiagram() {
  return (
    <figure className={`not-prose ${styles.lifecycle}`}>
      <svg
        viewBox="0 0 500 160"
        role="img"
        aria-label="A message loads the session into memory. It hibernates after 30 idle seconds. The database retains the session throughout."
      >
        <defs>
          <pattern
            id="session-dots"
            width="5"
            height="5"
            patternUnits="userSpaceOnUse"
          >
            <circle cx="2" cy="2" r="1.2" fill="currentColor" />
          </pattern>
        </defs>
        <g fontSize="19" fill="var(--color-fd-foreground)">
          <text x="5" y="22">
            Message arrives
          </text>
          <text x="495" y="22" textAnchor="end">
            30 seconds idle
          </text>
          <text x="250" y="55" textAnchor="middle">
            In memory
          </text>
          <text x="250" y="149" textAnchor="middle">
            Stored in the database
          </text>
        </g>
        <path
          d="M5 108H79Q100 108 100 88T121 68H379Q400 68 400 88T421 108H495"
          fill="url(#session-dots)"
          stroke="currentColor"
          strokeWidth="2"
        />
        <path
          d="M100 32V107M400 32V107"
          stroke="currentColor"
          strokeDasharray="3 4"
        />
        <path d="M5 116H495" stroke="currentColor" strokeWidth="5" />
        <circle cx="100" cy="88" r="5" fill="currentColor" />
        <circle cx="400" cy="88" r="5" fill="currentColor" />
      </svg>
    </figure>
  );
}

export function DecisionSplitDiagram() {
  return (
    <figure
      className={`not-prose ${styles.architecture}`}
      aria-label="The kernel returns effects. The runtime returns new events."
    >
      <div className={styles.pair}>
        <div>
          <strong>Kernel</strong>
          <span>Decides permissions, budgets and the next step</span>
        </div>
        <div>
          <strong>Runtime</strong>
          <span>Calls models, runs tools and writes to storage</span>
        </div>
      </div>
      <svg viewBox="0 0 480 62" aria-hidden="true">
        <path
          d="M34 18H446l-8 -7m8 7 -8 7M446 46H34l8 -7m-8 7 8 7"
          stroke="currentColor"
          strokeWidth="2"
          fill="none"
        />
        <rect
          x="180"
          y="0"
          width="120"
          height="62"
          fill="var(--color-fd-background)"
        />
        <g fontSize="21" textAnchor="middle" fill="currentColor">
          <text x="240" y="24">
            Effects
          </text>
          <text x="240" y="53">
            Events
          </text>
        </g>
      </svg>
    </figure>
  );
}
