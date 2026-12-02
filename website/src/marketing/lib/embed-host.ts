import {
  buildEmbedSrc,
  buildFullDemoUrl,
  EMBED_NAVIGATE_EVENT,
  EMBED_READY_EVENT,
  resolveDemoOrigin,
} from "../data/embeds.mjs";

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
 * its iframe (immediately or via IntersectionObserver), listens for `cetra:embed-ready`, and
 * exposes `select()` for zero-reload postMessage switches.
 * On viewports narrower than 768px (`!matchMedia("(min-width: 768px)").matches`), skips booting
 * the iframe so phones keep the crisp scrollable screenshot poster.
 */
export function mountEmbedHost(root: HTMLElement, initial: EmbedTarget): EmbedHostHandle {
  const origin = resolveDemoOrigin(window.location.href, root.dataset.demoOrigin || undefined);
  const iframe = root.querySelector<HTMLIFrameElement>("[data-embed-iframe]");
  const labelEl = root.querySelector<HTMLElement>("[data-embed-label]");
  const demoLink = root.querySelector<HTMLAnchorElement>("[data-embed-demo-link]");
  const captionEl = root.querySelector<HTMLElement>("[data-embed-caption]");
  const posters = Array.from(root.querySelectorAll<HTMLElement>("[data-embed-poster]"));

  let current = initial;
  let started = false;
  let ready = false;
  let pendingPath: string | null = null;
  let intersected = root.dataset.embedLazy !== "true";
  const mq = window.matchMedia("(min-width: 768px)");

  const applyMeta = (target: EmbedTarget) => {
    if (labelEl) labelEl.textContent = target.label;
    if (captionEl) captionEl.textContent = target.caption;
    if (demoLink) demoLink.href = buildFullDemoUrl(origin, target.demoPath);
    for (const poster of posters) {
      poster.hidden = poster.dataset.embedPoster !== target.key;
    }
  };

  const bootIframe = () => {
    if (started || !iframe || !mq.matches) return;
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
  });

  mq.addEventListener("change", (event) => {
    if (event.matches && intersected) bootIframe();
  });

  if (root.dataset.embedLazy === "true" && "IntersectionObserver" in window) {
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          observer.disconnect();
          intersected = true;
          bootIframe();
        }
      },
      { rootMargin: "400px 0px" },
    );
    observer.observe(root);
  } else {
    intersected = true;
    bootIframe();
  }

  return {
    origin,
    select(target: EmbedTarget) {
      if (target.key === current.key) return;
      current = target;
      applyMeta(target);
      if (ready && iframe?.contentWindow) {
        iframe.contentWindow.postMessage({ type: EMBED_NAVIGATE_EVENT, to: target.path }, origin);
        pendingPath = null;
      } else if (started) {
        pendingPath = target.path;
      }
    },
  };
}
