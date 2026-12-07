import { DEMO_ORG_NAME, DEMO_ORG_SLUG } from "@/lib/demo-org";
import { LINK_ORG_HEADER } from "./assistant";
import { createEmbedDispatcherCore, type EmbedDispatch } from "./embed-fetch-core";
import { createFullMockModules } from "./embed-fetch-full";
import { MOCK_ORG } from "./projects";

const ORG_PATH = `/api/v1/orgs/${DEMO_ORG_SLUG}`;
const PROJECT_PREFIX = "/api/v1/projects/";

/**
 * The mocks' path for a Demo org path: the org `demo` becomes the mocks' org (`/api/v1/orgs/acme…`,
 * `/api/v1/projects/acme%2F<project>…`). Any other path is returned unchanged.
 */
export function mockPathOf(pathname: string): string {
  if (pathname === ORG_PATH || pathname.startsWith(`${ORG_PATH}/`)) {
    return `/api/v1/orgs/${MOCK_ORG}${pathname.slice(ORG_PATH.length)}`;
  }
  if (!pathname.startsWith(PROJECT_PREFIX)) {
    return pathname;
  }
  const rest = pathname.slice(PROJECT_PREFIX.length);
  const slashIndex = rest.indexOf("/");
  const segment = slashIndex === -1 ? rest : rest.slice(0, slashIndex);
  let decoded: string;
  try {
    decoded = decodeURIComponent(segment);
  } catch {
    return pathname;
  }
  if (!decoded.startsWith(`${DEMO_ORG_SLUG}/`)) {
    return pathname;
  }
  const project = decoded.slice(DEMO_ORG_SLUG.length + 1);
  const mapped = encodeURIComponent(`${MOCK_ORG}/${project}`);
  return `${PROJECT_PREFIX}${mapped}${slashIndex === -1 ? "" : rest.slice(slashIndex)}`;
}

let dispatch: EmbedDispatch | undefined;

/**
 * Answers a Demo org request from the demo.cetra.sh mock layer (D-C-35). The datasets are anchored
 * at the first call. A path no mock answers gets `404 not_found`: nothing reaches the server.
 */
export async function demoFetch(request: Request): Promise<Response> {
  if (!dispatch) {
    const now = Date.now();
    dispatch = createEmbedDispatcherCore(now, () => Promise.resolve(createFullMockModules(now)));
  }
  const dispatcher = dispatch;
  const url = new URL(request.url);
  url.pathname = mockPathOf(url.pathname);
  const body =
    request.method === "GET" || request.method === "HEAD" ? undefined : await request.arrayBuffer();
  // The assistant's answers link to the page's org, not the mocks' one.
  const headers = new Headers(request.headers);
  headers.set(LINK_ORG_HEADER, DEMO_ORG_SLUG);
  const mocked = new Request(url.href, {
    method: request.method,
    headers,
    body,
    signal: request.signal,
  });
  const response = await dispatcher(mocked);
  if (response?.ok && request.method === "GET" && new URL(request.url).pathname === ORG_PATH) {
    // The org itself: the Demo org's slug and name, not the mocks' (D-C-48).
    const org = (await response.json()) as Record<string, unknown>;
    return Response.json({ ...org, slug: DEMO_ORG_SLUG, name: DEMO_ORG_NAME });
  }
  return (
    response ??
    Response.json(
      { type: "about:blank", title: "Not Found", status: 404, code: "not_found" },
      { status: 404 },
    )
  );
}
