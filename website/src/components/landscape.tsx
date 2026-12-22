import { cn } from "@/lib/cn";

const scenes = {
  relay:
    'url("/relay.png") 15% bottom / max(100%, 60rem) clamp(20rem, 33.333vw, 36rem) no-repeat luminance',
  signal:
    'url("/signal.png") center bottom / max(100%, 46rem) 160% no-repeat luminance',
  tide: 'url("/tide.png") center bottom / max(100%, 52rem) clamp(17.333rem, 33.333vw, 36rem) no-repeat luminance',
};

export function Landscape({
  scene,
  className,
}: {
  scene: keyof typeof scenes;
  className?: string;
}) {
  return (
    <div
      aria-hidden="true"
      className={cn("bg-fd-primary opacity-20", className)}
      style={{ mask: scenes[scene] }}
    />
  );
}
