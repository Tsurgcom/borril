export type Line =
  | { kind: "user"; text: string }
  | { kind: "tool"; text: string }
  | { kind: "agent"; text: string };

export type Transcript = { title: string; lines: readonly Line[] };

const u = (text: string): Line => ({ kind: "user", text });
const t = (text: string): Line => ({ kind: "tool", text });
const a = (text: string): Line => ({ kind: "agent", text });

export const transcripts: readonly Transcript[] = [
  {
    title: "A shop",
    lines: [
      u("Where is order 1042?"),
      t("look_up_order"),
      a("It’s on its way. DHL will deliver it on Thursday."),
      u("Can it go to my office instead?"),
      t("update_address"),
      a("Done. It now goes to Veldstraat 12, reception desk."),
      u("Thanks!"),
      a("You’re welcome. I’ll message you when it’s out for delivery."),
    ],
  },
  {
    title: "Maths homework",
    lines: [
      u("Why is 3/4 ÷ 1/2 bigger than 3/4?"),
      t("explain_step"),
      a(
        "Dividing by a half asks how many halves fit into 3/4. One and a half do.",
      ),
      u("So 3/4 ÷ 1/4 is 3?"),
      t("check_answer"),
      a("Yes. Three quarters fit into three quarters."),
    ],
  },
  {
    title: "Train travel",
    lines: [
      u("Find a train from Lyon to Turin on Friday morning"),
      t("search_trains"),
      a("The 7:02 via Chambéry arrives at 11:48. A seat is €39."),
      u("Book it, window seat please"),
      t("reserve_seat"),
      a(
        "Booked: coach 4, seat 61, by the window. The ticket is in your email.",
      ),
    ],
  },
  {
    title: "Release notes",
    lines: [
      u("Draft the release notes for v2.4"),
      t("list_merged_prs"),
      a(
        "v2.4 adds CSV export, fixes the timezone bug in reports and drops Node 18.",
      ),
      u("Mention the new API rate limits too"),
      t("read_changelog"),
      a(
        "Added: the API now allows 600 requests a minute per key, up from 300.",
      ),
    ],
  },
  {
    title: "A bank",
    lines: [
      u("Has the refund for order 2291 gone through?"),
      t("get_refund"),
      a("Yes. €54.90 went back to your card on Monday."),
      u("What did I spend on groceries in May?"),
      t("sum_transactions"),
      a("€412.37 across 14 payments, €38 less than in April."),
    ],
  },
  {
    title: "A clinic",
    lines: [
      u("Can I move my physio appointment to next week?"),
      t("find_slots"),
      a("Dr Okafor has Tuesday at 9:15 or Thursday at 16:40."),
      u("Thursday"),
      t("reschedule"),
      a("Moved to Thursday 16:40. Bring your referral letter."),
    ],
  },
  {
    title: "A gym",
    lines: [
      u("Is the 6pm spin class full?"),
      t("class_roster"),
      a("Two bikes are left. Shall I take one for you?"),
      u("Yes please"),
      t("book_class"),
      a("You’re on bike 14. Doors open at 5:50."),
    ],
  },
  {
    title: "A restaurant",
    lines: [
      u("Book a table for four at 7:30 tomorrow"),
      t("check_availability"),
      a("Booked for four at 7:30. They hold the table for 15 minutes."),
      u("One of us is vegan"),
      t("add_booking_note"),
      a("Noted. The kitchen has three vegan mains tomorrow."),
    ],
  },
  {
    title: "On call",
    lines: [
      u("Why did checkout errors spike at 14:05?"),
      t("query_logs"),
      a("Payments timed out for six minutes after deploy 8812."),
      u("Roll it back"),
      t("rollback_deploy"),
      a("Rolled back to 8811. Errors are at zero again."),
    ],
  },
  {
    title: "Language practice",
    lines: [
      u("How do I say ‘I missed the bus’ in Dutch?"),
      t("translate"),
      a("‘Ik heb de bus gemist.’ Gemist rhymes with kist."),
      u("And ‘I’ll be ten minutes late’?"),
      a("‘Ik ben tien minuten te laat.’"),
    ],
  },
  {
    title: "Home insurance",
    lines: [
      u("A pipe burst in the kitchen. Am I covered?"),
      t("read_policy"),
      a("Yes, sudden water damage is covered. The excess is €150."),
      u("Start a claim"),
      t("open_claim"),
      a("Claim 77-310 is open. Upload a few photos when you can."),
    ],
  },
  {
    title: "A library",
    lines: [
      u("Renew everything I have out"),
      t("list_loans"),
      t("renew_loans"),
      a(
        "Three books renewed until 9 January. One has a hold, so it’s due Friday.",
      ),
      u("Which one?"),
      a("‘The Overstory’. Someone else is waiting for it."),
    ],
  },
  {
    title: "Recipes",
    lines: [
      u("I have leeks, eggs and feta. Dinner?"),
      t("search_recipes"),
      a("A leek and feta frittata. 25 minutes, one pan."),
      u("Scale it for six"),
      t("scale_recipe"),
      a("Use 9 eggs, 3 leeks and 300 g of feta. Bake for 30 minutes."),
    ],
  },
  {
    title: "Support desk",
    lines: [
      u("I can’t log in since I changed my phone"),
      t("check_2fa_devices"),
      a(
        "Your old phone still holds the code. I’ve sent a reset link to your email.",
      ),
      u("Got it, I’m in. Thanks"),
      a("Good. Your new phone is now the only trusted device."),
    ],
  },
];

export const slotSeconds = 24;

export type Event = {
  kind: Line["kind"];
  text: string;
  start: number;
  shown: number;
  end: number;
};

export type Timeline = { events: Event[]; fadeAt: number };

function schedule(transcript: Transcript): Timeline {
  const events: Event[] = [];
  let at = 0.5;
  for (const line of transcript.lines) {
    if (line.kind === "user") {
      const typed = at + Math.max(0.5, line.text.length * 0.04);
      events.push({
        kind: "user",
        text: line.text,
        start: at,
        shown: typed + 0.2,
        end: typed + 0.2,
      });
      at = typed + 0.5;
    } else if (line.kind === "tool") {
      const done = at + 0.7 + line.text.length * 0.03;
      events.push({
        kind: "tool",
        text: line.text,
        start: at,
        shown: at,
        end: done,
      });
      at = done + 0.25;
    } else {
      const end = at + 0.2 + line.text.length * 0.017;
      events.push({
        kind: "agent",
        text: line.text,
        start: at,
        shown: at,
        end,
      });
      at = end + 1.5;
    }
  }
  const total = at + 2.5;
  const scale = (slotSeconds - 0.6) / total;
  for (const event of events) {
    event.start = (event.start * scale) / slotSeconds;
    event.shown = (event.shown * scale) / slotSeconds;
    event.end = (event.end * scale) / slotSeconds;
  }
  return { events, fadeAt: (slotSeconds - 0.6) / slotSeconds };
}

export const timelines: readonly Timeline[] = transcripts.map(schedule);

export type Shown = { id: number; text: string } & (
  | { kind: "user" }
  | { kind: "tool"; done: boolean }
  | { kind: "agent"; done: boolean }
);

export type PhoneState = {
  shown: Shown[];
  typing: string;
  opacity: number;
};

export function phoneState(index: number, phase: number): PhoneState {
  const timeline = timelines[index] ?? timelines[0];
  const shown: Shown[] = [];
  let typing = "";
  for (const [id, event] of (timeline?.events ?? []).entries()) {
    if (phase < event.start) break;
    if (event.kind === "user") {
      if (phase < event.shown) {
        const typedEnd = event.shown - 0.2 / slotSeconds;
        const k = Math.min(1, (phase - event.start) / (typedEnd - event.start));
        typing = event.text.slice(0, Math.ceil(event.text.length * k));
        break;
      }
      shown.push({ id, kind: "user", text: event.text });
    } else if (event.kind === "tool") {
      shown.push({
        id,
        kind: "tool",
        text: event.text,
        done: phase >= event.end,
      });
    } else {
      const k = Math.min(1, (phase - event.start) / (event.end - event.start));
      const cut = event.text.length * k;
      const space = event.text.indexOf(" ", Math.floor(cut));
      const text =
        k >= 1
          ? event.text
          : event.text.slice(0, space < 0 ? event.text.length : space);
      shown.push({ id, kind: "agent", text, done: k >= 1 });
    }
  }
  const fade = timeline?.fadeAt ?? 1;
  const opacity =
    phase < fade ? 1 : Math.max(0, 1 - (phase - fade) / (0.35 / slotSeconds));
  return { shown, typing, opacity };
}
