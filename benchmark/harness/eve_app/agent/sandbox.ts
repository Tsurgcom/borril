import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { defineSandbox } from "eve/sandbox";
import { HostSandbox } from "eve/sandbox/host";

export const environment = HostSandbox.environment();

export default defineSandbox(({ session }) => {
  const cwd = join(process.env.BENCH_DIR ?? "/tmp", `work-${session.id}`);
  mkdirSync(cwd, { recursive: true });
  return environment.open({ cwd });
});
