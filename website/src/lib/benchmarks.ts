export type Bar = {
  name: string;
  detail?: string;
  own?: boolean;
  value: number;
  label: string;
};

export type BarChartData = { title: string; note: string; rows: Bar[] };

export type Series = {
  name: string;
  own?: boolean;
  points: { x: number; y: number; label: string }[];
  label?: { text: string; short?: string; side: "above" | "below" | "right" };
};

export type LineChartData = {
  title: string;
  note: string;
  x: { min: number; max: number; ticks: { at: number; label: string }[] };
  y: { max: number; ticks: { at: number; label: string }[] };
  series: Series[];
};

export const memory: BarChartData = {
  title: "Memory for 100 agents",
  note: "Same task on 2 CPU cores, with a simulated model",
  rows: [
    { name: "Borril", own: true, value: 42, label: "42 MiB" },
    { name: "Pi Durable", value: 226, label: "226 MiB" },
    { name: "Codex app-server", value: 261, label: "261 MiB" },
    { name: "fx", value: 266, label: "266 MiB" },
    { name: "eve", value: 852, label: "852 MiB" },
  ],
};

export const cpu: BarChartData = {
  title: "CPU time per turn",
  note: "With 100 agents running",
  rows: [
    { name: "Borril", own: true, value: 48, label: "48 ms" },
    { name: "fx", value: 52, label: "52 ms" },
    { name: "Pi Durable", value: 83, label: "83 ms" },
    { name: "Codex app-server", value: 189, label: "189 ms" },
    { name: "eve", value: 274, label: "274 ms" },
  ],
};

export const single: BarChartData = {
  title: "Memory for one agent",
  note: "Highest of three or four runs",
  rows: [
    { name: "fx", value: 5, label: "5 MiB" },
    { name: "Borril", own: true, value: 6, label: "6 MiB" },
    { name: "Codex", value: 47, label: "47 MiB" },
    { name: "Pi", value: 61, label: "61 MiB" },
    { name: "Pi Durable", value: 68, label: "68 MiB" },
    { name: "eve", value: 212, label: "212 MiB" },
    { name: "OpenCode", value: 274, label: "274 MiB" },
  ],
};

export const sandboxed: BarChartData = {
  title: "Sandboxed agents on 2 CPU cores and 4 GB",
  note: "More is better, but microVMs isolate more strongly",
  rows: [
    {
      name: "Borril",
      detail: "bubblewrap",
      own: true,
      value: 1000,
      label: "1,000",
    },
    { name: "Codex", detail: "microVM", value: 12, label: "12" },
  ],
};

export const history: BarChartData = {
  title: "Memory with 500,000 tokens of history",
  note: "Per agent, with 20 running",
  rows: [
    { name: "Borril", own: true, value: 4.5, label: "4.5 MiB" },
    { name: "Codex app-server", value: 9.3, label: "9.3 MiB" },
    { name: "Pi Durable", value: 21.1, label: "21.1 MiB" },
    { name: "eve", value: 45.7, label: "45.7 MiB" },
  ],
};

export const bursts: BarChartData = {
  title: "Turns per second in a burst of 1,000 sessions",
  note: "On 4 CPU cores, more is better",
  rows: [
    { name: "Borril", detail: "now", own: true, value: 939, label: "939" },
    { name: "Borril", detail: "1.1.2", value: 30, label: "30" },
  ],
};

export const growth: LineChartData = {
  title: "Memory as you add agents",
  note: "Total for all agents, in MiB",
  x: {
    min: 0,
    max: 1400,
    ticks: [
      { at: 100, label: "100" },
      { at: 500, label: "500" },
      { at: 1400, label: "1,400 agents" },
    ],
  },
  y: {
    max: 900,
    ticks: [
      { at: 0, label: "0" },
      { at: 300, label: "300" },
      { at: 600, label: "600" },
      { at: 900, label: "900" },
    ],
  },
  series: [
    {
      name: "Borril",
      own: true,
      points: [
        { x: 10, y: 9.9, label: "10 agents, 10 MiB" },
        { x: 100, y: 41.6, label: "100 agents, 42 MiB" },
        { x: 800, y: 240.8, label: "800 agents, 241 MiB" },
        { x: 1000, y: 292.4, label: "1,000 agents, 292 MiB" },
        { x: 1400, y: 391.1, label: "1,400 agents, 391 MiB" },
      ],
      label: { text: "1,400 Borril agents, 391 MiB", side: "above" },
    },
    {
      name: "eve",
      points: [{ x: 100, y: 852.3, label: "100 agents, 852 MiB" }],
      label: { text: "100 on eve, 852 MiB", side: "right" },
    },
    {
      name: "fx",
      points: [{ x: 100, y: 266.1, label: "100 agents, 266 MiB" }],
      label: {
        text: "fx 266, Codex app-server 261",
        short: "3 others",
        side: "above",
      },
    },
    {
      name: "Codex app-server",
      points: [{ x: 100, y: 260.5, label: "100 agents, 261 MiB" }],
    },
    {
      name: "Pi Durable",
      points: [{ x: 100, y: 226.3, label: "100 agents, 226 MiB" }],
      label: { text: "Pi Durable 226", short: "", side: "below" },
    },
  ],
};

export const context: LineChartData = {
  title: "Memory as conversations grow",
  note: "Per agent, 20 agents running, in MiB",
  x: {
    min: 100,
    max: 500,
    ticks: [
      { at: 100, label: "100k" },
      { at: 250, label: "250k" },
      { at: 500, label: "500k tokens" },
    ],
  },
  y: {
    max: 60,
    ticks: [
      { at: 0, label: "0" },
      { at: 20, label: "20" },
      { at: 40, label: "40" },
      { at: 60, label: "60" },
    ],
  },
  series: [
    {
      name: "eve",
      points: [
        { x: 100, y: 30.7, label: "100k tokens, 30.7 MiB" },
        { x: 250, y: 39.2, label: "250k tokens, 39.2 MiB" },
        { x: 500, y: 45.7, label: "500k tokens, 45.7 MiB" },
      ],
      label: { text: "eve 45.7", side: "above" },
    },
    {
      name: "Pi Durable",
      points: [
        { x: 100, y: 14.4, label: "100k tokens, 14.4 MiB" },
        { x: 250, y: 15, label: "250k tokens, 15.0 MiB" },
        { x: 500, y: 21.1, label: "500k tokens, 21.1 MiB" },
      ],
      label: { text: "Pi Durable 21.1", side: "above" },
    },
    {
      name: "Codex app-server",
      points: [
        { x: 100, y: 6.6, label: "100k tokens, 6.6 MiB" },
        { x: 250, y: 7.9, label: "250k tokens, 7.9 MiB" },
        { x: 500, y: 9.3, label: "500k tokens, 9.3 MiB" },
      ],
      label: { text: "Codex app-server 9.3", side: "above" },
    },
    {
      name: "Borril",
      own: true,
      points: [
        { x: 100, y: 2.2, label: "100k tokens, 2.2 MiB" },
        { x: 250, y: 3.1, label: "250k tokens, 3.1 MiB" },
        { x: 500, y: 4.5, label: "500k tokens, 4.5 MiB" },
      ],
      label: { text: "Borril 4.5", side: "below" },
    },
  ],
};
