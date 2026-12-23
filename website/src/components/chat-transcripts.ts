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
    agent: "Shopping assistant",
    earlier: [
      u("Do we still have coffee?"),
      t("check_pantry"),
      a("Half a bag. That’s enough until Thursday."),
      u("Nora’s back, so we’re four again"),
      a("Noted. I’ll plan for four from now on."),
    ],
    lines: [
      u("Plan five dinners and order the groceries"),
      t("check_pantry"),
      a("You have rice, eggs and garlic, so I’ll plan around those."),
      t("write_shopping_list"),
      a(
        "Ten items: salmon, leeks, feta, lemons, spinach, yoghurt, chickpeas, tortillas, coriander and coffee.",
      ),
      t("compare_prices"),
      a("€52.40 for all ten, delivered tomorrow at 18:00. Any changes?"),
      u("Cod instead of salmon"),
      t("update_list"),
      a("Swapped. It’s €48.90 now. Do you approve the payment?"),
      u("Approved"),
      t("place_order"),
      a("Paid. Now I’ll put the five dinners in your calendar."),
      t("add_to_calendar"),
    ],
  },
  {
    agent: "Maths tutor",
    earlier: [
      u("Can you check question 4?"),
      t("read_photo"),
      a("2/3 + 1/6 is 5/6, so yes, that’s right."),
      u("I have a test on Friday"),
      a("Then let’s practice what you find hardest."),
    ],
    lines: [
      u("Make me a practice test"),
      t("review_past_answers"),
      a("You lose most points when you divide fractions."),
      t("write_questions"),
      a("I made 12 questions, and five of them are about dividing."),
      a("First one: what is 3/4 ÷ 1/2?"),
      u("3/8?"),
      t("check_answer"),
      a("Not quite, you multiplied. How many halves fit into 3/4?"),
      u("One and a half!"),
      t("check_answer"),
      a("Yes! I’ll swap two easy questions for harder ones."),
      t("adjust_test"),
    ],
  },
  {
    agent: "Travel agent",
    earlier: [
      u("Four of us want a long weekend away"),
      a("Lovely. How far do you want to travel from Lyon?"),
      u("Five hours at most, by train"),
      t("search_trains"),
      a("Turin, Marseille and Geneva all fit."),
    ],
    lines: [
      u("Turin! Plan three days for us"),
      t("search_trains"),
      a("The 7:02 on Friday arrives at 11:48. Four seats are €156."),
      t("search_hotels"),
      a("I found three hotels near the station with two double rooms."),
      a("Is breakfast or a balcony more important?"),
      u("Breakfast"),
      t("hold_rooms"),
      a("I’m holding two rooms until 20:00. The whole trip is €612."),
      a("Do you approve the booking?"),
      u("Yes, go ahead"),
      t("book_trip"),
      a("Booked. Next I’ll find a table for Friday evening."),
      t("search_restaurants"),
    ],
  },
  {
    agent: "Release manager",
    earlier: [
      u("What did we merge since v2.3?"),
      t("list_merged_prs"),
      a("31 pull requests: 12 fixes, 4 features, the rest is upkeep."),
      u("Anything that breaks existing setups?"),
      a("One. Node 18 no longer works."),
    ],
    lines: [
      u("Get v2.4 ready to ship"),
      t("run_test_suite"),
      a("1,284 tests pass and one fails, in the CSV export."),
      t("read_failure"),
      a("It expects a comma where German files use a semicolon."),
      t("open_pull_request"),
      a("I’ve opened a fix, and all the tests pass on it. Shall I merge it?"),
      u("Merge it"),
      t("merge_pull_request"),
      t("write_release_notes"),
      a("The notes are ready. Do you approve the v2.4 tag?"),
      u("Approved"),
      t("publish_release"),
    ],
  },
  {
    agent: "Bank assistant",
    earlier: [
      u("Freeze my card, I can’t find it"),
      t("freeze_card"),
      a("Your card ending in 4417 is frozen."),
      u("Found it! It was in my coat"),
      t("unfreeze_card"),
      a("Good news. The card works again."),
    ],
    lines: [
      u("I want to save €100 a month"),
      t("sum_transactions"),
      a("You have about €60 left each month, so we need €40 more."),
      t("find_subscriptions"),
      a("You pay for nine subscriptions. Three haven’t been used since May."),
      a("Together they cost €43 a month. Shall I cancel all three?"),
      u("Keep the newspaper"),
      t("draft_cancellations"),
      a("Two letters are ready. That saves €31. Do you approve them?"),
      u("Approve both"),
      t("send_letters"),
      a("Sent. I’ll look for the last €9 in your phone plan."),
      t("compare_phone_plans"),
    ],
  },
  {
    agent: "Clinic desk",
    earlier: [
      u("My shoulder is a lot better"),
      a("Glad to hear it. Keep doing the two morning exercises."),
      u("When is my next appointment?"),
      t("find_appointment"),
      a("Physiotherapy with Dr Okafor, this Friday at 11:00."),
    ],
    lines: [
      u("I can’t make Friday anymore"),
      t("find_slots"),
      a("Dr Okafor has Tuesday at 9:15 or Thursday at 16:40."),
      a("Your referral ends on Wednesday. Which do you prefer?"),
      u("Thursday, if that’s possible"),
      t("draft_referral_request"),
      a("Then you need a new referral. I’ve drafted a request to your GP."),
      a("May I share your last two reports with them?"),
      u("Yes, that’s fine"),
      t("send_request"),
      t("hold_slot"),
      a("Sent, and I’m holding Thursday 16:40 while we wait."),
      t("check_reply"),
    ],
  },
  {
    agent: "Running coach",
    earlier: [
      u("I ran 5 km without stopping!"),
      t("read_activity"),
      a("In 31:20, and your last kilometre was the fastest."),
      u("What’s next?"),
      a("A 10 km race would be a good goal."),
    ],
    lines: [
      u("Find me a race and a plan"),
      t("search_races"),
      a("There are four within 30 km of you before the summer."),
      t("read_activity"),
      a("The harbour run on 18 April gives you ten weeks. That’s enough."),
      a("Which three days can you train?"),
      u("Tuesday, Thursday and Sunday"),
      t("write_training_plan"),
      a("30 runs, with an easier week after every third one."),
      a("Entry is €22. Shall I sign you up?"),
      u("Yes, sign me up"),
      t("enter_race"),
      a("You’re in. I’m adding the runs to your watch."),
      t("sync_watch"),
    ],
  },
  {
    agent: "Restaurant host",
    earlier: [
      u("Are you open on Mondays?"),
      a("Yes, from 17:30. The kitchen closes at 22:00."),
      u("Do you do parties?"),
      t("check_rooms"),
      a("Yes, the back room seats up to 20."),
    ],
    lines: [
      u("Plan a birthday dinner for 14"),
      t("check_availability"),
      a("The back room is free on Saturday from 19:00."),
      a("Does anyone have an allergy or a diet?"),
      u("Two vegans, one nut allergy"),
      t("ask_kitchen"),
      a("The chef can make every course without nuts."),
      t("draft_menu"),
      a("Three courses with two vegan mains, €38 each. Is that all right?"),
      u("Perfect. And a cake?"),
      t("order_cake"),
      a("A lemon cake for 14 adds €45. Do you approve the €577?"),
      u("Approved"),
      t("send_confirmation"),
    ],
  },
  {
    agent: "On-call engineer",
    earlier: [
      u("Is anything on fire?"),
      t("list_alerts"),
      a("One alert: checkout errors rose to 4%."),
      u("Which region?"),
      t("query_metrics"),
      a("Only eu-west. The others stayed under 0.1%."),
    ],
    lines: [
      u("Find out why and fix it"),
      t("query_logs"),
      a("Payments started to time out at 14:05."),
      t("list_deploys"),
      a("Deploy 8812 went out at 14:03. I’ll compare it with 8811."),
      t("diff_deploys"),
      a("It cut the payment timeout from 10 seconds to 1."),
      a("I can roll back eu-west now. Do you approve?"),
      u("Approved, roll it back"),
      t("rollback_deploy"),
      a("Errors are falling: 4%, 1.2%, 0.1%."),
      t("open_pull_request"),
      a("I’ve opened a fix for the timeout. Who should review it?"),
      u("Ask Priya"),
      t("request_review"),
    ],
  },
  {
    agent: "Language tutor",
    earlier: [
      u("I’m moving to Ghent in March"),
      a("Leuk! Then we’ll practice what you need there."),
      u("My Dutch is still very basic"),
      t("read_progress"),
      a("You know 340 words. That’s a good start."),
    ],
    lines: [
      u("Help me call about a flat"),
      t("find_listings"),
      a("I found a real listing we can practice with."),
      t("write_dialogue"),
      a("I’m the landlord. Start with: ‘Is het appartement nog vrij?’"),
      u("Is het appartement nog vrij?"),
      t("check_pronunciation"),
      a("Heel goed! ‘Ja. Wanneer wil je komen kijken?’"),
      a("They ask when you want to visit. What do you say?"),
      u("Morgen om drie uur"),
      t("check_grammar"),
      a("Perfect. I’ll save the new words as flashcards."),
      t("make_flashcards"),
    ],
  },
  {
    agent: "Insurance advisor",
    earlier: [
      u("What’s my policy number?"),
      t("find_policy"),
      a("HI-20877. It covers the house and what’s in it."),
      u("Does that include the shed?"),
      a("Yes, up to €5,000, as long as it has a lock."),
    ],
    lines: [
      u("A pipe burst in the kitchen!"),
      a("I’m sorry. Is the water off now?"),
      u("Yes, but the floor is ruined"),
      t("read_policy"),
      a("You’re covered for sudden water damage. The excess is €150."),
      t("open_claim"),
      a("Claim 77-310 is open. Please send me a few photos."),
      u("Just uploaded six"),
      t("assess_photos"),
      a("About 12 m² of floor and two cabinets are damaged."),
      t("find_plumbers"),
      a("A plumber can come today at 16:00. Shall I send her?"),
      u("Yes please"),
      t("book_plumber"),
    ],
  },
  {
    agent: "Librarian",
    earlier: [
      u("Do you have ‘Piranesi’?"),
      t("search_catalogue"),
      a("Two copies, both at the Dock branch."),
      u("Keep one for me"),
      t("place_hold"),
      a("It’s behind the desk until Saturday."),
    ],
    lines: [
      u("Pick ten books for our book club"),
      t("read_loan_history"),
      a("You all like short novels with odd houses in them."),
      t("search_catalogue"),
      a("I have 23 candidates. Do you want any non-fiction?"),
      u("Two, about nature"),
      t("draft_reading_list"),
      a("Ten books, one a month from January, none over 350 pages."),
      t("check_copies"),
      a("Eight have enough copies. May I order the other two?"),
      u("Yes, order them"),
      t("request_copies"),
      a("Ordered. I’ll reserve the January book for all six of you."),
      t("place_holds"),
    ],
  },
  {
    agent: "Cooking coach",
    earlier: [
      u("What can I do with stale bread?"),
      t("search_recipes"),
      a("Panzanella, French toast or croutons."),
      u("French toast it is"),
      a("Good choice. Use four eggs for eight slices."),
    ],
    lines: [
      u("Eight people for dinner on Saturday"),
      a("Nice! Is there anything they don’t eat?"),
      u("One vegetarian, no shellfish"),
      t("search_recipes"),
      a("Leek tart, roast squash with feta, then a pear crumble."),
      t("scale_recipes"),
      a("I scaled everything to eight. You need two baking trays."),
      t("plan_timeline"),
      a("Make the crumble on Friday. On Saturday you start at 16:30."),
      a("Shall I send you the shopping list?"),
      u("Yes, and set the timers"),
      t("send_list"),
      t("set_timers"),
    ],
  },
  {
    agent: "Account support",
    earlier: [
      u("The app keeps asking for a code"),
      t("find_account"),
      a("That’s two-step sign-in. The code is in your authenticator app."),
      u("I don’t have that app anymore"),
      a("No problem. Did you change phones recently?"),
    ],
    lines: [
      u("Yes, last weekend"),
      t("check_2fa_devices"),
      a("Your old phone still holds the code. I’ll check it’s really you."),
      t("send_email_code"),
      a("I’ve emailed you six digits. What are they?"),
      u("204 981"),
      t("verify_code"),
      a("Thanks, that’s right."),
      t("review_sign_ins"),
      a("I see one sign-in from Porto on Monday. Was that you?"),
      u("No, I’ve never been there"),
      a("Then I’d like to sign out every device. Do you approve?"),
      u("Yes, do it"),
      t("sign_out_devices"),
    ],
  },
];

export const slotSeconds = 38;
export const fadeSeconds = 0.35;
export const enterSeconds = 0.3;

export type Event = Line & { start: number; shown: number; end: number };

const lastWork = 1.6;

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
      next = end + 1.1;
    }
    events.push({ ...line, start: at, shown, end });
    at = next;
  }
  const last = events[events.length - 1];
  const scale = (slotSeconds - fadeSeconds) / (last.start + lastWork);
  last.end = (slotSeconds + 1) / scale;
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
