type Detail = [name: string, value: string];

export type Bar = {
  name: string;
  value: number;
  label: string;
  details: Detail[];
};

export type BarChartData = { title: string; note: string; rows: Bar[] };

export type LineChartData = {
  title: string;
  note: string;
  x: { unit: string; ticks: number[] };
  unit: string;
  ticks: number[];
  series: string[];
  points: { x: number; [series: string]: number }[];
};

const hundred: Record<string, Detail[]> = {
  Borril: [
    ["Memory", "42 MiB"],
    ["CPU per turn", "48 ms"],
    ["Median turn", "14.3 s"],
    ["Runs as", "one process, sandboxed"],
  ],
  "Pi Durable": [
    ["Memory", "226 MiB"],
    ["CPU per turn", "83 ms"],
    ["Median turn", "14.0 s"],
    ["Runs as", "one process"],
  ],
  Codex: [
    ["Memory", "261 MiB"],
    ["CPU per turn", "189 ms"],
    ["Median turn", "14.3 s"],
    ["Runs as", "one app-server"],
  ],
  fx: [
    ["Memory", "266 MiB"],
    ["CPU per turn", "52 ms"],
    ["Median turn", "14.3 s"],
    ["Runs as", "a process per turn"],
  ],
  eve: [
    ["Memory", "852 MiB"],
    ["CPU per turn", "274 ms"],
    ["Median turn", "19.4 s"],
    ["Runs as", "one server"],
  ],
};

const at100 = (name: string, value: number, unit: string): Bar => ({
  name,
  value,
  label: `${value}\u00a0${unit}`,
  details: hundred[name],
});

const alone = (name: string, value: number, memory: string, cpu: string) => ({
  name,
  value,
  label: `${value}\u00a0MiB`,
  details: [
    ["Memory", `${memory} MiB`],
    ["CPU per turn", `${cpu} ms`],
  ] satisfies Detail[],
});

const longHistory = (name: string, value: number, cpu: number) => ({
  name,
  value,
  label: `${value}\u00a0MiB`,
  details: [
    ["Memory per agent", `${value} MiB`],
    ["CPU per turn", `${cpu} ms`],
  ] satisfies Detail[],
});

export const memory: BarChartData = {
  title: "Memory for 100 agents",
  note: "Same task on 2 CPU cores, with a simulated model",
  rows: [
    at100("Borril", 42, "MiB"),
    at100("Pi Durable", 226, "MiB"),
    at100("Codex", 261, "MiB"),
    at100("fx", 266, "MiB"),
    at100("eve", 852, "MiB"),
  ],
};

export const cpu: BarChartData = {
  title: "CPU time per turn",
  note: "With 100 agents running",
  rows: [
    at100("Borril", 48, "ms"),
    at100("fx", 52, "ms"),
    at100("Pi Durable", 83, "ms"),
    at100("Codex", 189, "ms"),
    at100("eve", 274, "ms"),
  ],
};

export const single: BarChartData = {
  title: "Memory for one agent",
  note: "Highest of three or four runs",
  rows: [
    alone("fx", 5, "4–5", "82–106"),
    alone("Borril", 6, "5–6", "67–80"),
    alone("Codex", 47, "46–47", "500–1,120"),
    alone("Pi", 61, "60–61", "646–820"),
    alone("Pi Durable", 68, "67–68", "269–340"),
    alone("eve", 212, "208–212", "1,007–1,398"),
    alone("OpenCode", 274, "267–274", "2,644–3,175"),
  ],
};

export const sandboxed: BarChartData = {
  title: "Sandboxed agents on 2 CPU cores and 4 GB",
  note: "Codex uses microVMs, which isolate more strongly",
  rows: [
    {
      name: "Borril",
      value: 1000,
      label: "1,000",
      details: [
        ["Sandbox", "bubblewrap"],
        ["Memory per agent", "0.29 MiB"],
      ],
    },
    {
      name: "Codex",
      value: 12,
      label: "12",
      details: [
        ["Sandbox", "microVM"],
        ["Memory per agent", "274 MiB"],
      ],
    },
  ],
};

export const history: BarChartData = {
  title: "Memory with 500,000 tokens of history",
  note: "Per agent, with 20 running",
  rows: [
    longHistory("Borril", 4.5, 60),
    longHistory("Codex", 9.3, 86),
    longHistory("Pi Durable", 21.1, 167),
    longHistory("eve", 45.7, 560),
  ],
};

export const growth: LineChartData = {
  title: "Memory as you add agents",
  note: "Shown as far as each kept up",
  x: { unit: "agents", ticks: [0, 500, 1000, 1400] },
  unit: "MiB",
  ticks: [0, 400, 800, 1200],
  series: ["eve", "fx", "Codex", "Pi Durable", "Borril"],
  points: [
    {
      x: 10,
      eve: 360.9,
      fx: 27.5,
      Codex: 120,
      "Pi Durable": 118.4,
      Borril: 9.9,
    },
    {
      x: 100,
      eve: 852.3,
      fx: 266.1,
      Codex: 260.5,
      "Pi Durable": 226.3,
      Borril: 41.6,
    },
    {
      x: 200,
      eve: 985.3,
      fx: 557.9,
      Codex: 471.8,
      "Pi Durable": 332.8,
      Borril: 68.5,
    },
    { x: 400, fx: 1121.8, Codex: 875.1, "Pi Durable": 481.7, Borril: 118.8 },
    { x: 800, "Pi Durable": 518.4, Borril: 240.8 },
    { x: 1000, "Pi Durable": 662.1, Borril: 292.4 },
    { x: 1400, Borril: 391.1 },
  ],
};

export const context: LineChartData = {
  title: "Memory as conversations grow",
  note: "Per agent, with 20 running",
  x: { unit: "tokens", ticks: [100_000, 250_000, 500_000] },
  unit: "MiB",
  ticks: [0, 25, 50],
  series: ["eve", "Pi Durable", "Codex", "Borril"],
  points: [
    { x: 100_000, eve: 30.7, "Pi Durable": 14.4, Codex: 6.6, Borril: 2.2 },
    { x: 250_000, eve: 39.2, "Pi Durable": 15, Codex: 7.9, Borril: 3.1 },
    { x: 500_000, eve: 45.7, "Pi Durable": 21.1, Codex: 9.3, Borril: 4.5 },
  ],
};
