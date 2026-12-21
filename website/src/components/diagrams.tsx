import styles from "./diagrams.module.css";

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
