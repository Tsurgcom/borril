export type Work<T> = Generator<number | undefined, T, void>;

const slice = 6;

const rest = (ms = 0) => new Promise<void>((resume) => setTimeout(resume, ms));

export async function finish<T>(work: Work<T>, wanted: () => boolean) {
  await rest();
  let from = performance.now();
  while (wanted()) {
    const step = work.next();
    if (step.done) return step.value;
    if (!step.value && performance.now() - from < slice) continue;
    await rest(step.value);
    from = performance.now();
  }
  return null;
}
