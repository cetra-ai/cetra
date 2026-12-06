import type { Schema } from "@/api/types";
import { readEventStream } from "@/lib/event-stream";

/** The Demo org's URL slug (D-C-35). The server reserves it, so no real org takes it. */
export const DEMO_ORG_SLUG = "demo";

/** The Demo org project the first screen opens (D-FR-3): the mocks' `support-bot`. */
export const DEMO_PROJECT_SLUG = "support-bot";

/**
 * The Demo org's name in the app (D-C-48): the mocks call their org "Acme", which a user's own org
 * may be named too. The website previews keep "Acme".
 */
export const DEMO_ORG_NAME = "cetra demo";

/**
 * The membership the web app adds to the signed-in user's orgs (D-C-35). Its id is the mocks' org
 * (`fixtures/api/static/org.json`); `owner`, so no control is hidden.
 */
export const DEMO_MEMBERSHIP: Schema<"OrgMembership"> = {
  id: "01900000-0000-7000-8000-000000000010",
  slug: DEMO_ORG_SLUG,
  name: DEMO_ORG_NAME,
  role: "owner",
};

/**
 * On in the production build and `vite --mode server`. Off in the mock builds (`vite`,
 * `--mode demo`) and in tests, where the mocks already answer every org.
 */
export function demoOrgEnabled(): boolean {
  return import.meta.env.MODE === "production" || import.meta.env.MODE === "server";
}

export function isDemoOrg(slug: string): boolean {
  return slug === DEMO_ORG_SLUG;
}

/** Whether an API project ref (`<org>/<project>`) is in the Demo org. */
export function isDemoProjectRef(ref: string | undefined): boolean {
  return ref?.startsWith(`${DEMO_ORG_SLUG}/`) === true;
}

/** `me` with the Demo membership last. Unchanged when the demo org is off or `me` already has it. */
export function withDemoOrg<T extends { orgs: Schema<"OrgMembership">[] }>(me: T): T {
  if (!demoOrgEnabled() || me.orgs.some((org) => isDemoOrg(org.slug))) {
    return me;
  }
  return { ...me, orgs: [...me.orgs, DEMO_MEMBERSHIP] };
}

const ORG_PATH = `/api/v1/orgs/${DEMO_ORG_SLUG}`;
const PROJECT_PREFIX = "/api/v1/projects/";

/**
 * Whether a same-origin API path (a `URL.pathname`, still percent-encoded) is the Demo org's:
 * `/api/v1/orgs/demo`, `/api/v1/orgs/demo/…`, or `/api/v1/projects/<ref>…` whose decoded `<ref>`
 * starts with `demo/`.
 */
export function isDemoApiPath(pathname: string): boolean {
  if (pathname === ORG_PATH || pathname.startsWith(`${ORG_PATH}/`)) {
    return true;
  }
  if (!pathname.startsWith(PROJECT_PREFIX)) {
    return false;
  }
  const rest = pathname.slice(PROJECT_PREFIX.length);
  const slashIndex = rest.indexOf("/");
  const segment = slashIndex === -1 ? rest : rest.slice(0, slashIndex);
  try {
    return decodeURIComponent(segment).startsWith(`${DEMO_ORG_SLUG}/`);
  } catch {
    return false;
  }
}

/** A fetch-based `EventSource` for the Demo org's streams, which never reach the network. */
export class DemoEventSource extends EventTarget {
  private readonly controller = new AbortController();

  constructor(url: string) {
    super();
    void this.run(url);
  }

  close(): void {
    this.controller.abort();
  }

  private async run(url: string): Promise<void> {
    try {
      const response = await fetch(url, {
        headers: { Accept: "text/event-stream" },
        signal: this.controller.signal,
      });
      if (!response.ok) {
        void response.body?.cancel().catch(() => {});
      } else {
        this.dispatchEvent(new Event("open"));
        await readEventStream(response, {
          signal: this.controller.signal,
          onBlock: (block) => {
            this.dispatchEvent(new MessageEvent(block.event, { data: block.data }));
          },
        });
      }
    } catch {
      // An abort by close(), or a request that failed: the error event below reports the end.
    }
    if (!this.controller.signal.aborted) {
      this.dispatchEvent(new Event("error"));
    }
  }
}

/** The lazily loaded mock layer. A failed chunk load is retried on the next request. */
let loading: Promise<typeof import("@/mocks/demo-org")> | undefined;

function loadDemoMocks(): Promise<typeof import("@/mocks/demo-org")> {
  loading ??= import("@/mocks/demo-org").catch((error: unknown) => {
    loading = undefined;
    throw error;
  });
  return loading;
}

function isMeWithOrgs(value: unknown): value is Schema<"Me"> {
  return (
    typeof value === "object" && value !== null && Array.isArray((value as { orgs?: unknown }).orgs)
  );
}

/**
 * Wraps `globalThis.fetch` (D-C-35): a same-origin request with a Demo path is answered by
 * `demoFetch` from the lazily imported `@/mocks/demo-org`; the answer to a same-origin
 * `GET /api/auth/me` gets the Demo membership; anything else passes through. Returns a function
 * that restores the previous fetch.
 */
export function installDemoOrg(): () => void {
  const previous = globalThis.fetch;
  const original = previous.bind(globalThis);

  globalThis.fetch = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const rawUrl =
      typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const url = new URL(rawUrl, window.location.href);
    if (url.origin !== window.location.origin) {
      return original(input, init);
    }

    if (isDemoApiPath(url.pathname)) {
      const request =
        input instanceof Request
          ? init === undefined
            ? input
            : new Request(input, init)
          : new Request(url.href, init);
      const { demoFetch } = await loadDemoMocks();
      return demoFetch(request);
    }

    const response = await original(input, init);
    const method = (
      init?.method ?? (input instanceof Request ? input.method : "GET")
    ).toUpperCase();
    if (
      url.pathname !== "/api/auth/me" ||
      method !== "GET" ||
      !response.ok ||
      response.status === 204 ||
      response.status === 205
    ) {
      return response;
    }

    const text = await response.text();
    const headers = new Headers(response.headers);
    headers.delete("content-length");
    headers.delete("content-encoding");
    const passthrough = () =>
      new Response(text, {
        status: response.status,
        statusText: response.statusText,
        headers,
      });

    let parsed: unknown;
    try {
      parsed = JSON.parse(text);
    } catch {
      return passthrough();
    }
    if (!isMeWithOrgs(parsed)) {
      return passthrough();
    }
    return new Response(JSON.stringify(withDemoOrg(parsed)), {
      status: response.status,
      statusText: response.statusText,
      headers,
    });
  };

  return () => {
    globalThis.fetch = previous;
  };
}
