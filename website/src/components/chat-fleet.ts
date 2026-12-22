export type Conversation = {
  ask: string;
  tool: string;
  answer: string;
};

export const conversations: readonly Conversation[] = [
  {
    ask: "Can I swap the blue jacket for a size M?",
    tool: "check_stock",
    answer:
      "Size M is in stock. I’ve started the exchange and emailed you the return label.",
  },
  {
    ask: "Why is 3/4 ÷ 1/2 bigger than 3/4?",
    tool: "explain_step",
    answer:
      "Dividing by a half asks how many halves fit into 3/4. One and a half do, so it’s 1.5.",
  },
  {
    ask: "Draft the release notes for v2.4",
    tool: "list_merged_prs",
    answer:
      "v2.4 adds CSV export, fixes the timezone bug in reports and drops Node 18.",
  },
  {
    ask: "Find a train from Lyon to Turin on Friday morning",
    tool: "search_trains",
    answer: "The 7:02 via Chambéry arrives at 11:48. A seat is €39.",
  },
  {
    ask: "Book a table for four at 7:30 tomorrow",
    tool: "check_availability",
    answer: "Booked for four at 7:30. They hold the table for 15 minutes.",
  },
  {
    ask: "Has the refund for order 2291 gone through?",
    tool: "get_refund",
    answer: "Yes. €54.90 went back to your card on Monday.",
  },
  {
    ask: "Summarise yesterday’s support tickets",
    tool: "query_tickets",
    answer:
      "41 tickets: 18 about login codes, 9 about invoices, and the rest were one-offs.",
  },
  {
    ask: "What’s a Spanish word for “very tired”?",
    tool: "dictionary",
    answer: "Agotado. Rendido works too and sounds a little more casual.",
  },
  {
    ask: "Move my dentist appointment to next week",
    tool: "find_slots",
    answer:
      "Tuesday at 10:15 was free, so I moved it and sent you the details.",
  },
  {
    ask: "Why did last night’s build fail?",
    tool: "read_ci_log",
    answer: "The migration test timed out on step 4. A rerun passed.",
  },
  {
    ask: "Is the Lisbon flight still on time?",
    tool: "flight_status",
    answer: "TP 1335 is on time. Boarding starts at 14:20 from gate 12.",
  },
  {
    ask: "Check my essay intro for comma splices",
    tool: "grammar_check",
    answer:
      "There are two in the first paragraph. Split the second sentence after “results”.",
  },
  {
    ask: "Reorder the oat milk I got last month",
    tool: "repeat_order",
    answer: "Six litres of oat milk are in your cart, arriving Thursday.",
  },
  {
    ask: "Which invoices are overdue?",
    tool: "list_invoices",
    answer: "Three: Halden & Co, Mira Studio and Fenwick, €4,210 in total.",
  },
  {
    ask: "Plan two days in Kyoto with kids",
    tool: "search_places",
    answer:
      "Day one: Fushimi Inari early, then the railway museum. Day two: Arashiyama by boat.",
  },
  {
    ask: "Cancel my gym membership after this month",
    tool: "update_plan",
    answer:
      "Done. Your last payment is on the 28th and access ends on the 31st.",
  },
  {
    ask: "How do I balance Fe + O₂ → Fe₂O₃?",
    tool: "explain_step",
    answer:
      "4 Fe + 3 O₂ → 2 Fe₂O₃. Balance the oxygen first: six on each side.",
  },
  {
    ask: "Translate the delivery note into German",
    tool: "translate",
    answer:
      "Bitte bei Nr. 4 klingeln. Das Paket kann beim Nachbarn abgegeben werden.",
  },
  {
    ask: "What changed on the pricing page this week?",
    tool: "diff_page",
    answer: "The team plan went from €12 to €14 a seat. The FAQ is the same.",
  },
  {
    ask: "Find a quiet hotel near the station in Ghent",
    tool: "search_hotels",
    answer: "Hotel Harmony is a six-minute walk away, rated 9.1, €128 a night.",
  },
  {
    ask: "Did the 4 pm payroll run finish?",
    tool: "job_status",
    answer: "It finished at 4:07 and sent 212 payslips.",
  },
  {
    ask: "Suggest a dinner with chickpeas and spinach",
    tool: "search_recipes",
    answer:
      "Chana saag: 25 minutes in one pan, and you have everything but ginger.",
  },
  {
    ask: "Return the headphones from order 8817",
    tool: "create_return",
    answer: "The return is open. Drop the parcel at a post office by the 9th.",
  },
  {
    ask: "What’s due for chemistry on Friday?",
    tool: "get_assignments",
    answer: "Lab report 3 on titration, and the quiz on chapter 7.",
  },
  {
    ask: "Add a changelog entry for the auth fix",
    tool: "edit_file",
    answer:
      "Added under Fixed: sessions no longer expire early after a password reset.",
  },
  {
    ask: "Reserve a court for Saturday at 9",
    tool: "book_court",
    answer: "Court 2 is yours from 9 to 10. Pay the €12 at the desk.",
  },
];
