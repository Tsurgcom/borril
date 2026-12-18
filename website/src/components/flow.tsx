import type { ReactNode } from "react";
import styles from "./flow.module.css";

export function Flow({ children }: { children: ReactNode }) {
  return <div className={`not-prose ${styles.flow}`}>{children}</div>;
}

export function Branches({ children }: { children: ReactNode }) {
  return <div className={`not-prose ${styles.branches}`}>{children}</div>;
}

export function WireFrame() {
  return (
    <figure className={`not-prose ${styles.frame}`}>
      <div>
        <strong>4 bytes</strong>
        <span>Length (N)</span>
        <code>u32 BE</code>
      </div>
      <div>
        <strong>N bytes</strong>
        <span>JSON-RPC message</span>
        <code>UTF-8</code>
      </div>
    </figure>
  );
}

export function PackedResult() {
  return (
    <figure
      className={`not-prose ${styles.frame} ${styles.packed}`}
      aria-label="Packed 64-bit WebAssembly result"
    >
      <div>
        <strong>Pointer</strong>
        <span>Bits 63–32</span>
        <code>ptr</code>
      </div>
      <div>
        <strong>Byte length</strong>
        <span>Bits 31–0</span>
        <code>len</code>
      </div>
    </figure>
  );
}
