/**
 * The name of every option in `T`. A list of this type that misses a name, or has one too many,
 * does not compile.
 */
export type OptionNames<T> = Readonly<Record<keyof T, true>>;

type LastParameter<Parameters extends readonly unknown[]> =
  Required<Parameters> extends readonly [...unknown[], infer Last] ? Last : never;

/** The options object a class is constructed from. */
export type ConstructorOptions<Class extends abstract new (...args: never) => unknown> =
  LastParameter<ConstructorParameters<Class>>;

type OptionsOf<Method> = Method extends (...args: infer Parameters) => unknown
  ? LastParameter<Parameters>
  : never;

type TakesOptions<Method> = [OptionsOf<Method>] extends [never]
  ? false
  : unknown extends OptionsOf<Method>
    ? false
    : OptionsOf<Method> extends readonly unknown[] | ((...args: never) => unknown)
      ? false
      : OptionsOf<Method> extends object
        ? Record<never, never> extends OptionsOf<Method>
          ? true
          : false
        : false;

/**
 * The option names of every method of `T` whose last parameter is an object of optional
 * settings, by method. A method missing from a table of this type does not compile either.
 */
export type MethodOptionNames<T> = {
  readonly [Name in keyof T as TakesOptions<T[Name]> extends true ? Name : never]: OptionNames<
    OptionsOf<T[Name]>
  >;
};

const MOST_LISTED = 12;

/**
 * Refuses an options object with a name the caller does not know, such as a misspelled one.
 *
 * Only plain objects are checked: an instance of a class may carry fields of its own. The message
 * never shows a value, which may be secret.
 *
 * @param owner What takes the options, as the user wrote it, such as `"Session.run"`.
 * @param options What the user passed.
 * @param names Every valid name, typed with `OptionNames` so that it follows the options' type.
 * @throws {TypeError} A name is unknown. The message suggests the closest valid one.
 */
export function refuseUnknownOptions(
  owner: string,
  options: unknown,
  names: Readonly<Record<string, true>>,
): void {
  if (typeof options !== "object" || options === null) return;
  const prototype = Object.getPrototypeOf(options);
  if (prototype !== Object.prototype && prototype !== null) return;
  for (const name of Object.keys(options)) {
    if (!Object.hasOwn(names, name)) {
      throw new TypeError(`${owner} has no option '${name}'${hint(name, Object.keys(names))}`);
    }
  }
}

function hint(name: string, valid: readonly string[]): string {
  const closest = closestName(name, valid);
  if (closest !== null) return `; did you mean '${closest}'?`;
  return valid.length <= MOST_LISTED ? `; it takes ${valid.join(", ")}` : "";
}

function closestName(name: string, valid: readonly string[]): string | null {
  const given = plain(name);
  let closest: string | null = null;
  let fewest = Number.POSITIVE_INFINITY;
  for (const candidate of valid) {
    const known = plain(candidate);
    const [short, long] = given.length < known.length ? [given, known] : [known, given];
    const edits = editDistance(given, known);
    const near = edits <= Math.floor(long.length / 4);
    const isStart = short.length >= 4 && long.startsWith(short);
    if ((near || isStart) && edits < fewest) {
      closest = candidate;
      fewest = edits;
    }
  }
  return closest;
}

function plain(name: string): string {
  return name.replace(/[-_\s]/g, "").toLowerCase();
}

function editDistance(from: string, to: string): number {
  const far = from.length + to.length;
  let above: number[] = [];
  let row = Array.from({ length: to.length + 1 }, (_, index) => index);
  for (let index = 0; index < from.length; index++) {
    const next = [index + 1];
    for (let column = 0; column < to.length; column++) {
      const same = from[index] === to[column];
      const swapped = from[index] === to[column - 1] && from[index - 1] === to[column];
      next.push(
        Math.min(
          (row[column] ?? far) + (same ? 0 : 1),
          (row[column + 1] ?? far) + 1,
          (next[column] ?? far) + 1,
          swapped ? (above[column - 1] ?? far) + 1 : far,
        ),
      );
    }
    above = row;
    row = next;
  }
  return row[to.length] ?? far;
}
