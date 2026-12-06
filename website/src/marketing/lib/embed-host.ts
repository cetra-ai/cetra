import {
  buildEmbedSrc,
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  resolveDemoOrigin,
} from "../data/embeds.mjs";

const TOAST_DURATION_MS = 5000;
const SWITCH_FALLBACK_MS = 900;
const POSTER_FALLBACK_MS = 6000;
/** Share of the preview that must be on screen before a phone loads it. */
const BOOT_RATIO_PHONE = 0.4;
/** Preload margin for below-the-fold embeds on desktop so they don't compete with the hero. */
const BOOT_ROOT_MARGIN_DESKTOP = "400px 0px";

export interface EmbedTarget {
  key: string;
  path: string;
  label: string;
  caption: string;
}

export interface EmbedHostHandle {
  /** Switches title bar, poster and caption, and navigates the iframe via postMessage. */
  select(target: EmbedTarget): void;
}

/**
 * Validates and rebuilds a same-origin relative poster path so DOM-parsed JSON
 * cannot inject an arbitrary scheme or external URL into an `<img>` element.
 */
function safePosterSrc(raw: unknown): string | null {
  if (typeof raw !== "string" || !raw.startsWith("/") || raw.startsWith("//")) return null;
  try {
    const parsed = new URL(raw, window.location.origin);
    if (parsed.origin !== window.location.origin) return null;
    const safePath = parsed.pathname
      .split("/")
      .map((segment) => encodeURIComponent(segment))
      .join("/");
    const safeQuery = Array.from(parsed.searchParams.entries())
      .map(([key, value]) => `${encodeURIComponent(key)}=${encodeURIComponent(value)}`)
      .join("&");
    return safeQuery ? `${safePath}?${safeQuery}` : safePath;
  } catch {
    return null;
  }
}

/**
 * Hydrates a `[data-live-embed]` element: syncs initial metadata (`applyMeta(initial)`), mounts
 * its iframe at once on wide screens, and on a phone once a good part of it is on screen (there
 * even the hero's preview starts below the fold), listens for
 * `cetra:embed-ready` and `cetra:embed-blocked`, and exposes `select()` for zero-reload switches.
 */
export function mountEmbedHost(root: HTMLElement, initial: EmbedTarget): EmbedHostHandle {
  const origin = resolveDemoOrigin(window.location.href, root.dataset.demoOrigin || undefined);
  const iframe = root.querySelector<HTMLIFrameElement>("[data-embed-iframe]");
  const labelEl = root.querySelector<HTMLElement>("[data-embed-label]");
  const captionEl = root.querySelector<HTMLElement>("[data-embed-caption]");
  const toastEl = root.querySelector<HTMLElement>("[data-embed-toast]");
  const toastCloseBtn = root.querySelector<HTMLButtonElement>("[data-embed-toast-close]");
  const posterImg = root.querySelector<HTMLImageElement>("[data-embed-poster]");
  let posterMap: Record<string, { src: string; alt: string }> | null = null;
  const posterJson = root.querySelector<HTMLScriptElement>("[data-embed-posters]")?.textContent;
  if (posterJson) {
    try {
      const parsed = JSON.parse(posterJson) as unknown;
      if (parsed && typeof parsed === "object") {
        posterMap = {};
        for (const [key, entry] of Object.entries(parsed as Record<string, unknown>)) {
          if (!entry || typeof entry !== "object") continue;
          const src = safePosterSrc((entry as { src?: unknown }).src);
          const alt = (entry as { alt?: unknown }).alt;
          if (src && typeof alt === "string") {
            posterMap[key] = { src, alt };
          }
        }
      }
    } catch {
      posterMap = null;
    }
  }

  let current = initial;
  let started = false;
  let ready = false;
  let inView = !("IntersectionObserver" in window);
  let visibleSent = false;
  let pendingPath: string | null = null;
  let toastTimer: number | null = null;
  let toastPaused = false;
  let switchTimer: number | null = null;
  let fallbackTimer: number | null = null;

  const clearFallbackTimer = () => {
    if (fallbackTimer !== null) {
      window.clearTimeout(fallbackTimer);
      fallbackTimer = null;
    }
  };

  const clearSwitching = () => {
    if (switchTimer !== null) {
      window.clearTimeout(switchTimer);
      switchTimer = null;
    }
    delete root.dataset.embedSwitching;
  };

  const beginSwitching = () => {
    clearSwitching();
    root.dataset.embedSwitching = "true";
    switchTimer = window.setTimeout(clearSwitching, SWITCH_FALLBACK_MS);
  };

  const notifyVisible = () => {
    if (visibleSent || !ready || !inView || !iframe?.contentWindow) return;
    visibleSent = true;
    iframe.contentWindow.postMessage({ type: EMBED_VISIBLE_EVENT }, origin);
  };

  const clearToastTimer = () => {
    if (toastTimer !== null) {
      window.clearTimeout(toastTimer);
      toastTimer = null;
    }
  };

  const hideToast = () => {
    clearToastTimer();
    toastPaused = false;
    if (toastEl) toastEl.hidden = true;
  };

  const scheduleToastHide = () => {
    clearToastTimer();
    if (!toastEl || toastEl.hidden || toastPaused) return;
    toastTimer = window.setTimeout(() => {
      hideToast();
    }, TOAST_DURATION_MS);
  };

  const showToast = () => {
    if (!toastEl) return;
    if (!toastEl.hidden) {
      // Already showing: hide it and force a reflow, so the notice visibly
      // replays its entrance on every blocked click.
      toastEl.hidden = true;
      void toastEl.offsetWidth;
    }
    toastEl.hidden = false;
    scheduleToastHide();
  };

  toastCloseBtn?.addEventListener("click", hideToast);
  toastEl?.addEventListener("pointerenter", () => {
    toastPaused = true;
    clearToastTimer();
  });
  toastEl?.addEventListener("pointerleave", () => {
    toastPaused = false;
    scheduleToastHide();
  });
  toastEl?.addEventListener("focusin", () => {
    toastPaused = true;
    clearToastTimer();
  });
  toastEl?.addEventListener("focusout", (event) => {
    if (event.relatedTarget instanceof Node && toastEl.contains(event.relatedTarget)) return;
    toastPaused = false;
    scheduleToastHide();
  });

  const applyMeta = (target: EmbedTarget) => {
    if (labelEl) labelEl.textContent = target.label;
    if (captionEl) captionEl.textContent = target.caption;
    if (!ready && posterImg && posterMap?.[target.key]) {
      const next = posterMap[target.key];
      if (posterImg.getAttribute("src") !== next.src) {
        posterImg.src = next.src;
        posterImg.removeAttribute("srcset");
      }
      posterImg.alt = next.alt;
    }
  };

  const bootIframe = () => {
    if (started || !iframe) return;
    started = true;
    iframe.src = buildEmbedSrc(origin, current.path);
    if (posterImg) {
      fallbackTimer = window.setTimeout(() => {
        if (!ready) root.dataset.embedFallback = "true";
      }, POSTER_FALLBACK_MS);
    }
  };

  const stripEmbedParam = (href: unknown): string => {
    if (typeof href !== "string") return "";
    try {
      const url = new URL(href, origin);
      url.searchParams.delete("embed");
      return `${url.pathname}${url.search}${url.hash}`;
    } catch {
      return "";
    }
  };

  applyMeta(initial);

  window.addEventListener("message", (event) => {
    if (!iframe?.contentWindow) return;
    if (event.source !== iframe.contentWindow || event.origin !== origin) return;
    if (typeof event.data !== "object" || event.data === null) return;
    const data = event.data as { type?: unknown; href?: unknown };

    if (data.type === EMBED_BLOCKED_EVENT) {
      showToast();
      return;
    }
    if (data.type !== EMBED_READY_EVENT) return;

    if (pendingPath !== null) {
      if (stripEmbedParam(data.href) === stripEmbedParam(pendingPath)) {
        pendingPath = null;
      } else {
        const next = pendingPath;
        pendingPath = null;
        iframe.contentWindow.postMessage({ type: EMBED_NAVIGATE_EVENT, to: next }, origin);
        return;
      }
    }

    ready = true;
    clearFallbackTimer();
    delete root.dataset.embedFallback;
    root.dataset.embedReady = "true";
    clearSwitching();
    notifyVisible();
  });

  if ("IntersectionObserver" in window) {
    const viewObserver = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          viewObserver.disconnect();
          inView = true;
          notifyVisible();
        }
      },
      { threshold: 0.25 },
    );
    viewObserver.observe(root);
  }

  // Eager hero embeds boot immediately on desktop; below-the-fold embeds wait until they near the
  // viewport so they never compete with the hero for CPU/network. Phones wait until 40% is visible.
  const eager = root.dataset.embedEager === "true";
  const isPhone = window.matchMedia("(width < 768px)").matches;
  let bootObserver: IntersectionObserver | null = null;
  if ("IntersectionObserver" in window && (isPhone || !eager)) {
    bootObserver = new IntersectionObserver(
      (entries) => {
        const shouldBoot = isPhone
          ? entries.some((entry) => entry.intersectionRatio >= BOOT_RATIO_PHONE)
          : entries.some((entry) => entry.isIntersecting);
        if (shouldBoot) {
          bootObserver?.disconnect();
          bootObserver = null;
          bootIframe();
        }
      },
      isPhone
        ? { threshold: BOOT_RATIO_PHONE }
        : { rootMargin: BOOT_ROOT_MARGIN_DESKTOP, threshold: 0.01 },
    );
    bootObserver.observe(root);
  } else {
    bootIframe();
  }

  return {
    select(target: EmbedTarget) {
      if (target.key === current.key) return;
      current = target;
      hideToast();
      applyMeta(target);
      if (ready && iframe?.contentWindow) {
        beginSwitching();
        iframe.contentWindow.postMessage({ type: EMBED_NAVIGATE_EVENT, to: target.path }, origin);
        pendingPath = null;
      } else if (started) {
        pendingPath = target.path;
      } else {
        bootObserver?.disconnect();
        bootObserver = null;
        bootIframe();
      }
    },
  };
}
