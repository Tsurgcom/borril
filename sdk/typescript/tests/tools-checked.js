// @ts-check
import { s } from "../src/schema.ts";
import { tool } from "../src/tools.ts";

export const getWeather = tool({
  name: "get_weather",
  description: "Gets the current weather for a city.",
  params: {
    city: s.string("City name, such as Paris."),
    unit: s.enum(["c", "f"], "Temperature scale.").default("c"),
    days: s.integer("Days to forecast.").optional(),
  },
  run: async ({ city, unit, days }) => {
    /** @type {"c" | "f"} */
    const scale = unit;
    /** @type {number | undefined} */
    const horizon = days;
    // @ts-expect-error
    const missing = city.missing ?? null;
    return { city: city.toUpperCase(), unit: scale, days: horizon ?? missing };
  },
});

export const wrongField = tool({
  name: "wrong_field",
  params: { city: s.string() },
  // @ts-expect-error
  run: ({ town }) => town,
});
