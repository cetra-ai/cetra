import {
  buildEmbedSrc,
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  resolveDemoBase,
} from "../data/embeds.mjs";

const TOAST_DURATION_MS = 5000;
const SWITCH_FALLBACK_MS = 900;
const POSTER_FALLBACK_MS = 6000;
/** Share of the preview that must be on screen before a phone loads it. */
const BOOT_RATIO_PHONE = 0.4;
/** Preload margin for below-the-fold embeds on desktop so they don't compete with the hero. */
const BOOT_ROOT_MARGIN_DESKTOP = "400px 0px";
/** Breather before sequentially preloading the next below-the-fold embed once the hero is ready. */
const PRELOAD_IDLE_MS = 250;
const PRELOAD_IDLE_TIMEOUT_MS = 1000;

interface QueuedEmbed {
  boot: () => void;
  isStarted: () => boolean;
}

let activeBoots = 0;
let preloadTimer: number | null = null;
const preloadQueue: QueuedEmbed[] = [];

function saveDataEnabled(): boolean {
  const conn = (navigator as Navigator & { connection?: { saveData?: boolean } }).connection;
  return conn?.saveData === true;
}

function hasPendingEagerEmbed(): boolean {
  return (
    document.querySelector(
      '[data-live-embed][data-embed-eager="true"]:not([data-embed-ready="true"]):not([data-embed-fallback="true"])',
    ) !== null
  );
}

function scheduleNextPreload(): void {
  if (
    activeBoots > 0 ||
    hasPendingEagerEmbed() ||
    preloadTimer !== null ||
    preloadQueue.length === 0
  ) {
    return;
  }
  const run = () => {
    preloadTimer = null;
    if (activeBoots > 0 || hasPendingEagerEmbed()) return;
    while (preloadQueue.length > 0) {
      const next = preloadQueue.shift();
      if (next && !next.isStarted()) {
        next.boot();
        return;
      }
    }
  };
  preloadTimer = window.setTimeout(() => {
    if ("requestIdleCallback" in window) {
      window.requestIdleCallback(run, { timeout: PRELOAD_IDLE_TIMEOUT_MS });
    } else {
      run();
    }
  }, PRELOAD_IDLE_MS);
}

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
  const demoBase = resolveDemoBase(window.location.href, root.dataset.demoBase || undefined);
  const origin = new URL(demoBase, window.location.href).origin;
  const lite: boolean | "trace" =
    root.dataset.embedLite === "trace" ? "trace" : root.dataset.embedLite === "true";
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
  let settled = false;
  let inView = !("IntersectionObserver" in window);
  let visibleSent = false;
  let pendingPath: string | null = null;
  let toastTimer: number | null = null;
  let toastPaused = false;
  let switchTimer: number | null = null;
  let fallbackTimer: number | null = null;
  let bootObserver: IntersectionObserver | null = null;

  const markSettled = () => {
    if (settled || !started) return;
    settled = true;
    activeBoots = Math.max(0, activeBoots - 1);
    scheduleNextPreload();
  };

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

  const startFallbackTimer = () => {
    clearFallbackTimer();
    fallbackTimer = window.setTimeout(() => {
      if (!ready) {
        if (posterImg) root.dataset.embedFallback = "true";
        markSettled();
      }
    }, POSTER_FALLBACK_MS);
  };

  const bootIframe = () => {
    if (started || !iframe) return;
    started = true;
    bootObserver?.disconnect();
    bootObserver = null;
    activeBoots += 1;
    const src = buildEmbedSrc(demoBase, current.path, { lite });
    iframe.dataset.embedBootedSrc = src;
    iframe.src = src;
    startFallbackTimer();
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
    markSettled();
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

  // Eager hero embeds boot immediately on desktop (often already kicked off by LiveEmbed's inline
  // script during HTML parse); below-the-fold embeds queue 1-by-1 after the hero is ready (with
  // scroll/click promotion so fast scrollers never wait). Phones and Save-Data stay strictly
  // scroll-triggered.
  const eager = root.dataset.embedEager === "true";
  const isPhone = window.matchMedia("(width < 768px)").matches;
  const initialSrc = buildEmbedSrc(demoBase, current.path, { lite });
  const bootedHref = iframe?.dataset.embedBootedSrc
    ? new URL(iframe.dataset.embedBootedSrc, window.location.href).href
    : null;
  if (bootedHref === new URL(initialSrc, window.location.href).href) {
    started = true;
    if (root.dataset.embedReady === "true") {
      ready = true;
      settled = true;
      delete root.dataset.embedFallback;
      clearSwitching();
      notifyVisible();
      scheduleNextPreload();
    } else {
      activeBoots += 1;
      startFallbackTimer();
    }
  } else if ("IntersectionObserver" in window && (isPhone || !eager)) {
    bootObserver = new IntersectionObserver(
      (entries) => {
        const shouldBoot = isPhone
          ? entries.some((entry) => entry.intersectionRatio >= BOOT_RATIO_PHONE)
          : entries.some((entry) => entry.isIntersecting);
        if (shouldBoot) {
          bootIframe();
        }
      },
      isPhone
        ? { threshold: BOOT_RATIO_PHONE }
        : { rootMargin: BOOT_ROOT_MARGIN_DESKTOP, threshold: 0.01 },
    );
    bootObserver.observe(root);
    if (!isPhone && !eager && !saveDataEnabled()) {
      preloadQueue.push({ boot: bootIframe, isStarted: () => started });
      scheduleNextPreload();
    }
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
        bootIframe();
      }
    },
  };
}
