import {
  buildEmbedSrc,
  buildFullDemoUrl,
  EMBED_BLOCKED_EVENT,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  EMBED_VISIBLE_EVENT,
  resolveDemoOrigin,
} from "../data/embeds.mjs";

const TOAST_DURATION_MS = 5000;
const SWITCH_FALLBACK_MS = 900;

export interface EmbedTarget {
  key: string;
  path: string;
  demoPath: string;
  label: string;
  caption: string;
}

export interface EmbedHostHandle {
  /** Switches title bar, poster, caption, external demo link, and navigates the iframe via postMessage. */
  select(target: EmbedTarget): void;
  /** Returns the resolved demo origin in use. */
  origin: string;
}

/**
 * Hydrates a `[data-live-embed]` element: syncs initial metadata (`applyMeta(initial)`), mounts
 * its iframe (immediately or via IntersectionObserver with a 1200px preload margin), listens for
 * `cetra:embed-ready` and `cetra:embed-blocked`, and exposes `select()` for zero-reload switches.
 */
export function mountEmbedHost(root: HTMLElement, initial: EmbedTarget): EmbedHostHandle {
  const origin = resolveDemoOrigin(window.location.href, root.dataset.demoOrigin || undefined);
  const iframe = root.querySelector<HTMLIFrameElement>("[data-embed-iframe]");
  const labelEl = root.querySelector<HTMLElement>("[data-embed-label]");
  const demoLink = root.querySelector<HTMLAnchorElement>("[data-embed-demo-link]");
  const captionEl = root.querySelector<HTMLElement>("[data-embed-caption]");
  const toastEl = root.querySelector<HTMLElement>("[data-embed-toast]");
  const toastCloseBtn = root.querySelector<HTMLButtonElement>("[data-embed-toast-close]");

  let current = initial;
  let started = false;
  let ready = false;
  let inView = !("IntersectionObserver" in window);
  let visibleSent = false;
  let pendingPath: string | null = null;
  let toastTimer: number | null = null;
  let toastPaused = false;
  let switchTimer: number | null = null;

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
    if (demoLink) demoLink.href = buildFullDemoUrl(origin, target.demoPath);
  };

  const bootIframe = () => {
    if (started || !iframe) return;
    started = true;
    iframe.src = buildEmbedSrc(origin, current.path);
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

  if (root.dataset.embedLazy === "true" && "IntersectionObserver" in window) {
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          observer.disconnect();
          bootIframe();
        }
      },
      { rootMargin: "1200px 0px" },
    );
    observer.observe(root);
  } else {
    bootIframe();
  }

  return {
    origin,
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
      }
    },
  };
}
