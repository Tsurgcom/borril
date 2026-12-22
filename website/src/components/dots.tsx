export const dotCell = 4;

export function DotPattern({ id, fill }: { id: string; fill?: string }) {
  return (
    <>
      <radialGradient id={`${id}-dot`}>
        <stop offset="0.5" stopColor={fill ?? "currentColor"} />
        <stop offset="1" stopColor={fill ?? "currentColor"} stopOpacity="0" />
      </radialGradient>
      <pattern
        id={id}
        width={dotCell}
        height={dotCell}
        patternUnits="userSpaceOnUse"
      >
        <circle
          cx={dotCell / 2}
          cy={dotCell / 2}
          r="1.4"
          fill={`url(#${id}-dot)`}
          opacity="0.85"
        />
      </pattern>
    </>
  );
}
