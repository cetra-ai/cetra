// When a preview's alert notice comes in (LiveEmbed's `alert`): a short beat after the pointer
// first enters the preview, or, on a screen that cannot hover (a phone), a few seconds after the
// preview is half in view. It then stays. The CSS shows it once `data-embed-alert="shown"` is set
// and the preview is ready.

/** After the first hover, so it reads as the alert just firing. */
export const HOVER_DELAY_MS = 800;
/** After the preview comes into view on a screen without hover. */
export const IN_VIEW_DELAY_MS = 3000;

/**
 * Arms the alert of `root` (a `[data-live-embed]` element). `env` holds the browser pieces, so a
 * test can pass fakes: `canHover()`, `observe(element, onInView)` (calls `onInView` once the
 * element is half in view) and `setTimeout`. Returns nothing; the alert fires at most once.
 */
export function armEmbedAlert(root, env) {
  let armed = false;
  const show = (delay) => {
    if (armed) return;
    armed = true;
    env.setTimeout(() => {
      root.dataset.embedAlert = "shown";
    }, delay);
  };
  if (env.canHover()) {
    root.addEventListener("pointerenter", () => show(HOVER_DELAY_MS));
  } else {
    env.observe(root, () => show(IN_VIEW_DELAY_MS));
  }
}

/** The browser's pieces for `armEmbedAlert`. */
export function browserEnv() {
  return {
    canHover: () => window.matchMedia("(hover: hover)").matches,
    observe: (element, onInView) => {
      const observer = new IntersectionObserver(
        (entries) => {
          if (entries.some((entry) => entry.isIntersecting)) {
            observer.disconnect();
            onInView();
          }
        },
        { threshold: 0.5 },
      );
      observer.observe(element);
    },
    setTimeout: (callback, delay) => window.setTimeout(callback, delay),
  };
}
