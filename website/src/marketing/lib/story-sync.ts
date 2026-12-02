export const STORY_CHANGE_EVENT = "cetra:story-change" as const;

export type StoryId = "support" | "coding" | "voice" | "extraction";

const STORY_IDS: readonly StoryId[] = ["support", "coding", "voice", "extraction"];

let initialized = false;
let currentStory: StoryId = "support";

function isStoryId(value: string | null): value is StoryId {
  return value !== null && (STORY_IDS as readonly string[]).includes(value);
}

/**
 * Synchronizes all `[data-story-picker]` tablists on the page (click, ArrowLeft/ArrowRight/Home/End,
 * and `?story=` on load), updates `?story=` via `history.replaceState` while preserving existing
 * query parameters (`?demo=`) and `#hash`, and dispatches
 * `CustomEvent<{ story: StoryId }>("cetra:story-change")` on `document`.
 * Safe to call multiple times (idempotent initialization guard).
 */
export function initStorySync(): StoryId {
  if (initialized) return currentStory;
  initialized = true;

  const pickers = Array.from(document.querySelectorAll<HTMLElement>("[data-story-picker]")).map(
    (root) => Array.from(root.querySelectorAll<HTMLElement>('[role="tab"][data-story]')),
  );

  const applyStory = (story: StoryId, updateUrl: boolean) => {
    if (story === currentStory) return;
    currentStory = story;

    for (const tabs of pickers) {
      for (const tab of tabs) {
        const selected = tab.dataset.story === story;
        tab.setAttribute("aria-selected", String(selected));
        tab.tabIndex = selected ? 0 : -1;
        if (selected) {
          const list = tab.parentElement;
          if (list) {
            const t = tab.getBoundingClientRect();
            const l = list.getBoundingClientRect();
            if (t.left < l.left) list.scrollLeft -= l.left - t.left;
            else if (t.right > l.right) list.scrollLeft += t.right - l.right;
          }
        }
      }
    }

    if (updateUrl) {
      const url = new URL(window.location.href);
      url.searchParams.set("story", story);
      history.replaceState(null, "", url);
    }

    document.dispatchEvent(
      new CustomEvent<{ story: StoryId }>(STORY_CHANGE_EVENT, { detail: { story } }),
    );
  };

  for (const tabs of pickers) {
    tabs.forEach((tab, i) => {
      tab.addEventListener("click", () => {
        const story = tab.dataset.story ?? null;
        if (isStoryId(story)) applyStory(story, true);
      });
      tab.addEventListener("keydown", (event) => {
        let next: number | null = null;
        if (event.key === "ArrowRight") next = (i + 1) % tabs.length;
        else if (event.key === "ArrowLeft") next = (i - 1 + tabs.length) % tabs.length;
        else if (event.key === "Home") next = 0;
        else if (event.key === "End") next = tabs.length - 1;
        if (next === null) return;
        event.preventDefault();
        const nextTab = tabs[next];
        if (!nextTab) return;
        const story = nextTab.dataset.story ?? null;
        if (isStoryId(story)) applyStory(story, true);
        nextTab.focus();
      });
    });
  }

  const wanted = new URLSearchParams(window.location.search).get("story");
  if (isStoryId(wanted)) {
    applyStory(wanted, false);
  }

  return currentStory;
}
