import centres from "@/lib/country-centres.json";

function degrees(value: string | null, most: number) {
  if (!value || !/^-?\d{1,3}(\.\d{1,20})?$/.test(value)) return null;
  const number = Math.round(Number(value));
  return Math.abs(number) <= most ? number + 0 : null;
}

export function visitorPlace(headers: Headers) {
  const lat = degrees(headers.get("cf-iplatitude"), 90);
  const lon = degrees(headers.get("cf-iplongitude"), 180);
  if (lat !== null && lon !== null) return { lat, lon };
  const country = headers.get("cf-ipcountry") ?? "";
  const centre = Object.entries(centres).find(([code]) => code === country);
  return centre ? { lat: centre[1][0], lon: centre[1][1] } : null;
}
