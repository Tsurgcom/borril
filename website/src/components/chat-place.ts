import type { Place } from "@/components/chat-camera";

const patience = 2500;

const radians = (lat: number, lon: number): Place => ({
  lat: (lat * Math.PI) / 180,
  lon: (lon * Math.PI) / 180,
});

export const usualPlace = radians(51, 4);

async function fromServer() {
  const response = await fetch("/api/place", {
    signal: AbortSignal.timeout(patience),
  });
  if (response.status !== 200) return null;
  const { lat, lon } = await response.json();
  return Math.abs(lat) <= 90 && Math.abs(lon) <= 180 ? radians(lat, lon) : null;
}

async function fromTimeZone() {
  const { default: areas } = await import("@/components/chat-zones.json");
  const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  const slash = zone.indexOf("/");
  const area = Object.entries(areas).find(([name]) => {
    return name === zone.slice(0, slash);
  });
  const city = area?.[1]
    .split(",")
    .map((entry) => entry.split(" "))
    .find(([name]) => name === zone.slice(slash + 1));
  return city ? radians(Number(city[1]), Number(city[2])) : null;
}

export async function visitorPlace() {
  const place = await fromServer().catch(() => null);
  return place ?? (await fromTimeZone().catch(() => null)) ?? usualPlace;
}
