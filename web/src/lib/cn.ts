import { createCn } from "cn/config";

/**
 * Class merger aware of cetra's named type scale (`@theme` in `styles.css`).
 *
 * Without this registration, `tailwind-merge` treats `text-caption`..`text-display`
 * as text colours and silently drops an earlier `text-<color>` or `text-<size>`
 * token in the same `cn(...)` call.
 */
export const cn = createCn({
  extend: {
    classGroups: {
      "font-size": [{ text: ["caption", "body", "ui", "title", "heading", "display"] }],
    },
  },
});
