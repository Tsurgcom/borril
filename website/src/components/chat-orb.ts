const turn = 2.399963;

export function orbOf(index: number) {
  const angle = index * turn;
  return {
    x: Math.round(Math.cos(angle) * 9),
    y: Math.round(Math.sin(angle) * 6) - 5,
    depth: Math.round(20 + ((index * 5) % 14) * 3) / 100,
    ring: 10 + ((index * 3) % 8),
  };
}

export function orbStyle(index: number) {
  const { x, y, depth, ring } = orbOf(index);
  const mix = (color: string, share: number) =>
    `color-mix(in srgb, ${color} ${Math.round(share * 100)}%, var(--color-fd-primary))`;
  const line = "color-mix(in srgb, var(--shine) 45%, transparent)";
  return {
    backgroundImage: [
      `radial-gradient(circle at 20px 20px, transparent ${ring - 1.5}px, ${line} ${ring}px, transparent ${ring + 1.5}px)`,
      `radial-gradient(circle 34px at ${20 + x}px ${20 + y}px, ${mix("var(--shine)", 0.75)}, var(--color-fd-primary) 45%, ${mix("var(--shade)", depth)})`,
    ].join(),
  };
}
