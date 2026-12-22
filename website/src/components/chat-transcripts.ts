export type Line = { kind: "user" | "tool" | "agent"; text: string };

export type Transcript = {
  agent: string;
  earlier: readonly Line[];
  lines: readonly Line[];
};

const u = (text: string): Line => ({ kind: "user", text });
const t = (text: string): Line => ({ kind: "tool", text });
const a = (text: string): Line => ({ kind: "agent", text });

export const transcripts: readonly Transcript[] = [
  {
    agent: "Order support",
    earlier: [
      u("Is the oak lamp still in stock?"),
      a("Yes, 14 in black and 3 in white."),
      u("Do you ship it to Belgium?"),
      t("check_shipping"),
      a("Yes, in two to three days. Shipping is free over €40."),
      u("Then I’ll take one, in black"),
      t("place_order"),
      a("Ordered. Your order number is 1042 and the receipt is in your email."),
    ],
    lines: [
      u("Where is order 1042?"),
      t("look_up_order"),
      a("It left our warehouse yesterday. I’ll ask DHL where it is now."),
      t("track_parcel"),
      a(
        "It’s in Ghent and arrives on Thursday. I’ll tell you if that changes.",
      ),
      u("Can it go to my office instead?"),
      t("update_address"),
      a("Done. It now goes to Veldstraat 12, reception desk."),
      u("Thanks!"),
      a("You’re welcome. I’ll message you when it’s out for delivery."),
    ],
  },
  {
    agent: "Maths tutor",
    earlier: [
      u("Can you check question 4?"),
      t("read_photo"),
      a("2/3 + 1/6 is 5/6, so yes, that’s right."),
      u("And question 5?"),
      t("read_photo"),
      a("Nearly. You multiplied by 1/2, but the question divides by it."),
    ],
    lines: [
      u("Why is 3/4 ÷ 1/2 bigger than 3/4?"),
      t("draw_fractions"),
      a(
        "Dividing by a half asks how many halves fit into 3/4. One and a half do.",
      ),
      u("So 3/4 ÷ 1/4 is 3?"),
      t("check_answer"),
      a("Yes. Three quarters fit into three quarters."),
    ],
  },
  {
    agent: "Travel agent",
    earlier: [
      u("I need to be in Turin next weekend"),
      a("From Lyon? I can look at trains and buses."),
      u("Train. How long does it take?"),
      t("search_trains"),
      a("About four and a half hours, with one change in Chambéry."),
      u("Is there a direct one?"),
      a("Not in the morning. There’s a direct train at 17:40."),
    ],
    lines: [
      u("Find me one on Friday morning"),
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
    agent: "Release manager",
    earlier: [
      u("What did we merge since v2.3?"),
      t("list_merged_prs"),
      a("31 pull requests: 12 fixes, 4 features, the rest is upkeep."),
      u("Anything that breaks existing setups?"),
      t("read_diffs"),
      a("One. Node 18 no longer works, because the new parser needs Node 20."),
    ],
    lines: [
      u("Draft the release notes for v2.4"),
      t("write_draft"),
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
    agent: "Bank assistant",
    earlier: [
      u("Freeze my card, I can’t find it"),
      t("freeze_card"),
      a("Your card ending in 4417 is frozen. Nobody can pay with it."),
      u("Found it! It was in my coat"),
      t("unfreeze_card"),
      a("Good news. The card works again."),
    ],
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
    agent: "Clinic desk",
    earlier: [
      u("My shoulder is a lot better"),
      a("Glad to hear it. Keep doing the two morning exercises."),
      u("Will do. When is my next appointment?"),
      t("find_appointment"),
      a("Physiotherapy with Dr Okafor, this Friday at 11:00."),
      u("Do I need to bring anything?"),
      a("Your referral letter, and shoes you can walk in."),
    ],
    lines: [
      u("Can I move it to next week?"),
      t("find_slots"),
      a("Dr Okafor has Tuesday at 9:15 or Thursday at 16:40."),
      u("Thursday"),
      t("reschedule"),
      a("Moved to Thursday 16:40. You’ll get a reminder the day before."),
    ],
  },
  {
    agent: "Fitness trainer",
    earlier: [
      u("Is the pool open again?"),
      a("Yes, since this morning. It’s quietest before 8."),
      u("Too early! What’s on tonight?"),
      t("list_classes"),
      a("Yoga at 5, spin at 6 and boxing at 7:30."),
      u("Who teaches spin?"),
      a("Marta. It’s 45 minutes, mostly hills."),
    ],
    lines: [
      u("Is it full?"),
      t("class_roster"),
      a("Two bikes are left. Shall I take one for you?"),
      u("Yes please"),
      t("book_class"),
      a("You’re on bike 14. Doors open at 5:50."),
      u("Can I bring a friend?"),
      t("book_class"),
      a("Yes. I’ve kept bike 15 for them until 5 o’clock."),
    ],
  },
  {
    agent: "Restaurant host",
    earlier: [
      u("Are you open on Mondays?"),
      a("Yes, from 17:30. The kitchen closes at 22:00."),
      u("Can we bring the dog?"),
      a("Of course. There’s a bowl of water by the door."),
      u("Do you have tables outside?"),
      t("check_terrace"),
      a("Six, under a roof. They go first when it’s warm."),
    ],
    lines: [
      u("Book one for four at 7:30 tomorrow"),
      t("check_availability"),
      a("Booked for four at 7:30. We hold the table for 15 minutes."),
      u("One of us is vegan"),
      t("add_booking_note"),
      a("Noted. The kitchen has three vegan mains tomorrow."),
    ],
  },
  {
    agent: "On-call engineer",
    earlier: [
      u("Is anything on fire?"),
      t("list_alerts"),
      a("One alert: checkout errors rose to 4% and came back down."),
      u("Which region?"),
      t("query_metrics"),
      a("Only eu-west. The others stayed under 0.1%."),
    ],
    lines: [
      u("Why did it spike at 14:05?"),
      t("query_logs"),
      a("Payments timed out for six minutes after deploy 8812."),
      u("Roll it back"),
      t("rollback_deploy"),
      a("Rolled back to 8811. Errors are at zero again."),
    ],
  },
  {
    agent: "Language tutor",
    earlier: [
      u("Let’s practise being late"),
      a("Leuk! Start with an apology: ‘Sorry dat ik te laat ben.’"),
      u("Sorry dat ik te laat ben"),
      a("Perfect. ‘Dat’ sends the verb to the end, and you got it."),
      u("What if I’m only a little late?"),
      a("Say ‘een beetje te laat’. Now tell me why you’re late."),
    ],
    lines: [
      u("How do I say ‘I missed the bus’?"),
      t("look_up_phrase"),
      a("‘Ik heb de bus gemist.’ Gemist rhymes with kist."),
      u("And ‘I’ll be ten minutes late’?"),
      a("‘Ik ben tien minuten te laat.’"),
      u("Ik ben tien minuten te laat"),
      a("Heel goed. Next time we’ll order coffee."),
    ],
  },
  {
    agent: "Insurance advisor",
    earlier: [
      u("What’s my policy number?"),
      t("find_policy"),
      a("HI-20877. It covers the house and what’s in it."),
      u("Does that include the shed?"),
      t("read_policy"),
      a("Yes, up to €5,000, as long as it has a lock."),
    ],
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
    agent: "Librarian",
    earlier: [
      u("Do you have ‘Piranesi’?"),
      t("search_catalogue"),
      a("Two copies, both on the shelf at the Dock branch."),
      u("Keep one for me"),
      t("place_hold"),
      a("It’s behind the desk under your name until Saturday."),
    ],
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
    agent: "Cooking coach",
    earlier: [
      u("What can I do with stale bread?"),
      t("search_recipes"),
      a("Panzanella, French toast or croutons. Panzanella needs no oven."),
      u("No tomatoes left though"),
      a("Then French toast. You have eggs and milk on your list."),
      u("How long does it keep?"),
      a("Two days in the fridge. Toast it again before you eat it."),
    ],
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
    agent: "Account support",
    earlier: [
      u("The app keeps asking for a code"),
      t("find_account"),
      a("That’s two-step sign-in. The code is in your authenticator app."),
      u("I don’t have that app any more"),
      a("No problem. Can you still read your email?"),
      u("Yes, on my laptop"),
      a("Good, that’s all we need. Did you change phones recently?"),
    ],
    lines: [
      u("Yes, last weekend"),
      t("check_2fa_devices"),
      a(
        "Your old phone still holds the code. I’ve sent a reset link to your email.",
      ),
      u("Got it, I’m in. Thanks"),
      t("trust_device"),
      a("Good. Your new phone is now the only trusted device."),
    ],
  },
];

export const slotSeconds = 34;
export const fadeSeconds = 0.35;
export const enterSeconds = 0.3;

export type Event = Line & { start: number; shown: number; end: number };

const holdSeconds = 3.6;

function schedule({ earlier, lines }: Transcript): Event[] {
  const events: Event[] = [];
  let at = 0.9;
  for (const line of lines) {
    let shown = at;
    let end = at;
    let next = at;
    if (line.kind === "user") {
      shown = at + Math.max(0.5, line.text.length * 0.04) + 0.2;
      end = shown;
      next = end + 0.3;
    } else if (line.kind === "tool") {
      end = at + 0.6 + line.text.length * 0.03;
      next = end + 0.25;
    } else {
      end = at + 0.2 + line.text.length * 0.017;
      next = end + 1.4;
    }
    events.push({ ...line, start: at, shown, end });
    at = next;
  }
  const last = events.at(-1)?.end ?? 1;
  const scale = (slotSeconds - fadeSeconds - holdSeconds) / last;
  return [
    ...earlier.map((line) => ({ ...line, start: -9, shown: -9, end: -9 })),
    ...events.map((event) => ({
      ...event,
      start: event.start * scale,
      shown: event.shown * scale,
      end: event.end * scale,
    })),
  ];
}

export const timelines: readonly (readonly Event[])[] =
  transcripts.map(schedule);
