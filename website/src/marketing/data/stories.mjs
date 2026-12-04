// The homepage's four stories (design §12, D-W-24, D-W-25): for each of the seven pictures (the
// hero and the six product chapters), the screenshot's name, its Frame label, its alt and its
// one-line caption. The names are the shots of website/screenshots.json; LiveEmbed.astro turns
// a name into an image, because only a bundler import gives Astro's image pipeline its metadata.
// stories.test.mjs checks the shapes, the names and the words.

/** In the order they are shown. The first is the default (no JavaScript, or no or an unknown `?story=`). */
export const STORIES = /** @type {const} */ ([
  { id: "support", label: "Support agent" },
  { id: "coding", label: "Coding agent" },
  { id: "voice", label: "Voice agent" },
  { id: "extraction", label: "Document extraction" },
]);

/**
 * @typedef {object} PictureContent
 * @property {string} alt     what the picture shows, one sentence, for screen readers
 * @property {string} caption one line under the picture
 * @property {number} [start] makes the picture scroll: its frame is as tall as the chapter's tallest other picture,
 * and it opens `start` CSS px from its top (the coding transcript, which is much taller than the others)
 */

/**
 * @typedef {object} Picture
 * @property {string} id      "hero" or the chapter's id without "ch-"
 * @property {string} section the page's name, for the picker's accessible name
 * @property {string} base    the shot's base name in screenshots.json
 * @property {string | Record<string, string>} label the Frame's title-bar text; one per story when a record
 * @property {Record<string, PictureContent>} [stories] keyed by story id; absent for a shared picture
 * @property {PictureContent} [shared] one picture for every story, shown without the story picker: the
 * shot is `base` itself (the chapter's pages look the same in every story, M19 retake)
 */

/** @type {Picture[]} */
export const PICTURES = [
  {
    id: "hero",
    section: "Trace view",
    base: "marketing-trace-view",
    label: {
      support: "Traces · Support bot",
      coding: "Traces · Code agent",
      voice: "Traces · Voice desk",
      extraction: "Traces · Invoice pipeline",
    },
    stories: {
      support: {
        alt: "The cetra trace view: a support agent's trace where draft answer hits 429 rate_limit_exceeded on claude-sonnet-4-5 and falls back to gpt-4.1, adding 2.2 s of hidden latency.",
        caption:
          "Spot a rate-limited LLM call and the fallback that added 2 s before users notice.",
      },
      coding: {
        alt: "The cetra trace view: a coding agent's trace, where the first test run fails and the second passes after a fix, with its timeline, models, tokens and costs.",
        caption: "Find the failed test run, and the fix that followed, in one trace.",
      },
      voice: {
        alt: "The cetra trace view: a voice agent's trace for one caller turn, where a 1.22 s availability check is the longest step, with its timeline, models and costs.",
        caption: "Find the one slow tool call behind a voice turn that took 3.1 s.",
      },
      extraction: {
        alt: "The cetra trace view: an invoice extraction pipeline, where the schema check runs on the first extraction and the fields are extracted again, with its timeline and costs.",
        caption:
          "See the schema check send an invoice back for a second extraction, and what it cost.",
      },
    },
  },
  {
    id: "trace",
    section: "Trace",
    base: "marketing-trace-page",
    label: {
      support: "Session · Support bot",
      coding: "Trace · Code agent",
      voice: "Trace · Voice desk",
      extraction: "Traces · Invoice pipeline",
    },
    stories: {
      support: {
        alt: "The conversation of a support session: four turns with their scores and costs, the third asking whether it can schedule the export every week and scoring 0.3 on correctness, with a failed user-feedback mark.",
        caption: "Each turn of a session, with its score, so the bad answer stands out.",
      },
      coding: {
        alt: "A coding agent's transcript: the CSV fix request and plan, one line per tool call, a first patch whose run_tests line reads 1 failed, 47 passed, then a second patch and a run of 48 passed.",
        caption:
          "A token-budget check flagged the call: one read_file pulled a 12,000-row fixture into the context.",
        start: 540,
      },
      voice: {
        alt: "A voice agent's turn in the Chat view: the caller's 3.4 s recording with its transcript, one line for the calendar check with its slots 9:30 and 11:00 and its 2.91 s, and the agent's spoken reply with its transcript.",
        caption: "Hear the call, and see the availability check that took 2.9 s of a 3.5 s turn.",
      },
      extraction: {
        alt: "The trace list of the batch tagged batch-1119: process-invoice traces, each with its own invoice file, three failed ones at the top with the output Schema check failed twice, and a totals line of 200 traces, 3 errors and $0.48.",
        caption: "A 200-invoice batch, with its three failed invoices at the top.",
      },
    },
  },
  {
    id: "explore",
    section: "Assistant",
    base: "marketing-assistant",
    label: "Assistant",
    shared: {
      alt: "The assistant's window: the question which prompts got worse this week, a SQL step, the answer that kb-answer v13 dropped correctness from 0.85 to 0.78 with 62% of its downvotes quoting the old pricing page, and an offer to build a dashboard.",
      caption: "Ask which prompt got worse, and get the numbers and the cause.",
    },
  },
  {
    id: "issues",
    section: "Issues",
    base: "marketing-issue",
    label: "Issues",
    shared: {
      alt: "An issue page titled Answer contradicts its sources: 100 occurrences in 14 days, a bar for every day, and five examples, from a refund policy and a price to a booking, an invoice total and a test log.",
      caption: "Answers that contradict their sources, grouped into one issue with their examples.",
    },
  },
  {
    id: "evaluate",
    section: "Evaluate",
    base: "marketing-evaluate",
    label: "Experiments",
    shared: {
      alt: "The comparison of extract-invoice versions 3 and 4 on 300 invoices: total passes 99% against 97%, vat_number 96% against 91%, and cost $0.72 against $0.63.",
      caption: "Version 4 lifts vat_number from 91% to 96% on 300 invoices.",
    },
  },
  {
    id: "prompts",
    section: "Playground",
    base: "marketing-playground",
    label: "Playground",
    shared: {
      alt: "The playground with support-reply versions 2 and 3 side by side on a question about a weekly schedule: version 2 says you can export any time, and version 3 says cetra can't schedule exports yet and offers the export by hand.",
      caption: "Run two prompt versions on the same question, and see which one answers right.",
    },
  },
  {
    id: "alert",
    section: "Alerts",
    base: "marketing-alerts",
    label: "Alerts",
    shared: {
      alt: "The alerts page with seven rules, two firing, and the rule Error rate above 15% selected: firing for 12 minutes, last value 25.0%, the Pager webhook, and a 24-hour preview that jumps over its threshold in the last hour.",
      caption: "Know when the error rate, a score, the cost or an issue crosses your line.",
    },
  },
];

/**
 * The Explore chapter's examples, in the order they are shown; the first is the default. `label` is the
 * tab, `frame` the preview's title-bar text.
 */
export const EXPLORE_EXAMPLES = /** @type {const} */ ([
  {
    id: "ask",
    label: "Ask",
    frame: "Assistant",
    caption: "Ask which prompt got worse, and get the numbers and the cause.",
  },
  {
    id: "sql",
    label: "SQL",
    frame: "SQL · Support bot",
    caption: "Ask the same question in SQL: correctness fell from 0.85 to 0.78 with release v2.14.",
  },
  {
    id: "search",
    label: "Search",
    frame: "Traces · Support bot",
    caption:
      "Search every prompt and answer: “password” finds the reset questions and the SSO answers that mention it.",
  },
]);

/** The shot's name in screenshots.json, e.g. `shotName("hero", "voice")` is "marketing-trace-view-voice". */
export function shotName(pictureId, storyId) {
  const picture = pictureById(pictureId);
  const story = STORIES.find((s) => s.id === storyId);
  if (!story) throw new Error(`stories: unknown story "${storyId}"`);
  // A shared picture is the same shot in every story.
  if (picture.shared) return picture.base;
  // The first story keeps the bare name; the others add their id.
  const suffix = story.id === STORIES[0].id ? "" : `-${story.id}`;
  return `${picture.base}${suffix}`;
}

/** @returns {Picture} */
export function pictureById(pictureId) {
  const picture = PICTURES.find((p) => p.id === pictureId);
  if (!picture) throw new Error(`stories: unknown picture "${pictureId}"`);
  return picture;
}

/**
 * The panels of one picture: one per story, in STORIES order, or the one panel of a shared picture
 * (its `story` is "all").
 * @returns {{ story: string, shot: string, label: string, alt: string, caption: string, start?: number }[]}
 */
export function panelsOf(pictureId) {
  const picture = pictureById(pictureId);
  if (picture.shared) {
    if (typeof picture.label !== "string")
      throw new Error(`stories: shared picture "${pictureId}" needs one label`);
    return [{ story: "all", shot: picture.base, label: picture.label, ...picture.shared }];
  }
  return STORIES.map(({ id }) => {
    const content = picture.stories[id];
    if (!content) throw new Error(`stories: picture "${pictureId}" has no story "${id}"`);
    const label = typeof picture.label === "string" ? picture.label : picture.label[id];
    return { story: id, shot: shotName(pictureId, id), label, ...content };
  });
}
