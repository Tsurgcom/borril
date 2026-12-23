type Detail = [name: string, value: string];

export type Bar = {
  name: string;
  value: number;
  label: string;
  details: Detail[];
};

export type BarChartData = { title: string; note?: string; rows: Bar[] };

export type LineChartData = {
  title: string;
  note?: string;
  x: { unit: string; ticks: number[] };
  unit: string;
  ticks: number[];
  series: string[];
  points: { x: number; [series: string]: number }[];
};

const unsandboxed =
  "Not equal isolation: only Borril sandboxed its shell commands, in bubblewrap";

const hundred: Record<string, Detail[]> = {
  Borril: [
    ["Memory", "44 MiB"],
    ["CPU per turn", "58 ms"],
    ["Median turn", "13.9 s"],
    ["Runs as", "one process, sandboxed"],
  ],
  "Pi Durable": [
    ["Memory", "188 MiB"],
    ["CPU per turn", "82 ms"],
    ["Median turn", "14.4 s"],
    ["Runs as", "one process"],
  ],
  Codex: [
    ["Memory", "266 MiB"],
    ["CPU per turn", "203 ms"],
    ["Median turn", "14.3 s"],
    ["Runs as", "one app-server"],
  ],
  fx: [
    ["Memory", "276 MiB"],
    ["CPU per turn", "52 ms"],
    ["Median turn", "14.2 s"],
    ["Runs as", "a process per turn"],
  ],
  eve: [
    ["Memory", "1,053 MiB"],
    ["CPU per turn", "268 ms"],
    ["Median turn", "19.9 s"],
    ["Runs as", "one server"],
  ],
};

const at100 = (name: string, value: number, unit: string): Bar => ({
  name,
  value,
  label: `${value.toLocaleString("en-US")}\u00a0${unit}`,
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
  note: unsandboxed,
  rows: [
    at100("Borril", 44, "MiB"),
    at100("Pi Durable", 188, "MiB"),
    at100("Codex", 266, "MiB"),
    at100("fx", 276, "MiB"),
    at100("eve", 1053, "MiB"),
  ],
};

export const cpu: BarChartData = {
  title: "CPU time per turn with 100 agents",
  note: unsandboxed,
  rows: [
    at100("fx", 52, "ms"),
    at100("Borril", 58, "ms"),
    at100("Pi Durable", 82, "ms"),
    at100("Codex", 203, "ms"),
    at100("eve", 268, "ms"),
  ],
};

export const single: BarChartData = {
  title: "Memory for one agent",
  note: unsandboxed,
  rows: [
    alone("fx", 3, "3.2", "98"),
    alone("Borril", 6, "6.0", "97"),
    alone("Codex", 47, "47", "501"),
    alone("Pi", 63, "63", "645"),
    alone("Pi Durable", 67, "67", "337"),
    alone("eve", 211, "211", "1,284"),
    alone("OpenCode", 278, "278", "2,660"),
  ],
};

const inMicroVms = (name: string, value: number, memory: number): Bar => ({
  name,
  value,
  label: `${value}`,
  details: [
    ["Sandbox", "microVM"],
    ["Memory per agent", `${memory} MiB`],
  ],
});

export const sandboxed: BarChartData = {
  title: "Sandboxed agents on 4 CPU cores and 3.5 GB",
  note: "Not equal isolation: Borril uses bubblewrap, the others microVMs, which isolate more strongly",
  rows: [
    {
      name: "Borril",
      value: 2000,
      label: "2,000",
      details: [
        ["Sandbox", "bubblewrap"],
        ["Memory per agent", "0.32 MiB"],
      ],
    },
    inMicroVms("fx", 37, 91),
    inMicroVms("Pi", 19, 181),
    inMicroVms("Pi Durable", 18, 191),
    inMicroVms("Codex", 11, 315),
    inMicroVms("eve", 9, 375),
    inMicroVms("OpenCode", 7, 480),
  ],
};

export const history: BarChartData = {
  title: "Memory per agent with 500,000 tokens of history",
  note: unsandboxed,
  rows: [
    longHistory("Borril", 4.8, 66),
    longHistory("Codex", 9.9, 100),
    longHistory("Pi Durable", 18.9, 181),
    longHistory("eve", 43.9, 750),
  ],
};

export const growth: LineChartData = {
  title: "Memory as you add agents",
  note: unsandboxed,
  x: { unit: "agents", ticks: [0, 500, 1000, 1500, 2000] },
  unit: "MiB",
  ticks: [0, 500, 1000, 1500, 2000, 2500],
  series: ["eve", "fx", "Codex", "Pi Durable", "Borril"],
  points: [
    {
      x: 10,
      eve: 372.3,
      fx: 28.4,
      Codex: 77,
      "Pi Durable": 115.6,
      Borril: 11.5,
    },
    {
      x: 100,
      eve: 1053.1,
      fx: 276,
      Codex: 266.1,
      "Pi Durable": 188.4,
      Borril: 44,
    },
    { x: 200, fx: 577.2, Codex: 473.9, "Pi Durable": 361.6, Borril: 71.5 },
    { x: 400, fx: 1313, Codex: 889.1, "Pi Durable": 516.9, Borril: 143.7 },
    { x: 800, fx: 2302, Borril: 268.9 },
    { x: 1400, Borril: 453.5 },
    { x: 2000, Borril: 648.8 },
  ],
};

export const context: LineChartData = {
  title: "Memory as conversations grow",
  note: `Per agent, with 20 agents running. ${unsandboxed}`,
  x: { unit: "tokens", ticks: [100_000, 250_000, 500_000] },
  unit: "MiB",
  ticks: [0, 25, 50],
  series: ["eve", "Pi Durable", "Codex", "Borril"],
  points: [
    { x: 100_000, eve: 30.3, "Pi Durable": 9.6, Codex: 7.4, Borril: 2.4 },
    { x: 250_000, eve: 39.5, "Pi Durable": 14.6, Codex: 8.2, Borril: 3 },
    { x: 500_000, eve: 43.9, "Pi Durable": 18.9, Codex: 9.9, Borril: 4.8 },
  ],
};
