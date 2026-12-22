import type { ReactNode } from "react";
import styles from "@/components/benchmark.module.css";

const fleets = [
  { name: "Borril", mib: 42 },
  { name: "Pi Durable", mib: 226 },
  { name: "Codex app-server", mib: 261 },
  { name: "fx", mib: 266 },
  { name: "eve", mib: 852 },
];

const most = Math.max(...fleets.map(({ mib }) => mib));

export function FleetMemory({ children }: { children: ReactNode }) {
  return (
    <figure className="m-0 min-w-0">
      <figcaption className="font-medium">
        Memory to run 100 agents at once
      </figcaption>
      <ul className="mt-4 space-y-2.5 text-base">
        {fleets.map(({ name, mib }) => (
          <li key={name} className={styles.row} data-own={name === "Borril"}>
            <span>{name}</span>
            <span className={styles.track}>
              <span
                aria-hidden="true"
                className={styles.bar}
                style={{ width: `${(mib / most) * 100}%` }}
              />
              <span className="whitespace-nowrap">{mib} MiB</span>
            </span>
          </li>
        ))}
      </ul>
      <p className="mt-4 text-pretty text-sm leading-relaxed text-fd-muted-foreground">
        {children}
      </p>
    </figure>
  );
}
