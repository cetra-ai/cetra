import { $api, api } from "@/api/client";
import { projectRef } from "@/api/project-ref";
import type {
  CreateDashboard,
  Dashboard,
  DashboardSummary,
  SaveOverview,
  UpdateDashboard,
} from "./types";

/** Page size of the API list. The server allows up to 100. */
const DASHBOARD_PAGE = 100;
/** A list that repeats a cursor is an error, not a loop. */
const DASHBOARD_MAX_PAGES = 10;

/** The query key of the dashboard list. Invalidating it is a prefix match. */
export function dashboardsKey(org: string, project: string) {
  return $api.queryOptions("get", "/api/v1/projects/{project}/dashboards", {
    params: { path: { project: projectRef(org, project) }, query: { limit: 100 } },
  }).queryKey;
}

/** The query key of the stored Overview. */
export function overviewKey(org: string, project: string) {
  return $api.queryOptions("get", "/api/v1/projects/{project}/dashboards/overview", {
    params: { path: { project: projectRef(org, project) } },
  }).queryKey;
}

/** The query key of one dashboard. */
export function dashboardKey(org: string, project: string, id: string) {
  return $api.queryOptions("get", "/api/v1/projects/{project}/dashboards/{id}", {
    params: { path: { project: projectRef(org, project), id } },
  }).queryKey;
}

/** Every dashboard of the project, read page by page until `next_cursor` is null. */
export async function listDashboards(org: string, project: string): Promise<DashboardSummary[]> {
  const path = { project: projectRef(org, project) };
  const dashboards: DashboardSummary[] = [];
  const seen = new Set<string>();
  let cursor: string | undefined;
  for (let page = 1; page <= DASHBOARD_MAX_PAGES; page += 1) {
    const { data, error } = await api.GET("/api/v1/projects/{project}/dashboards", {
      params: { path, query: { limit: DASHBOARD_PAGE, cursor } },
    });
    if (error) {
      throw error;
    }
    if (!data) {
      throw new Error("Empty dashboard list response");
    }
    dashboards.push(...data.data);
    cursor = data.next_cursor ?? undefined;
    if (cursor === undefined) {
      return dashboards;
    }
    if (seen.has(cursor)) {
      throw new Error("Dashboard list repeated a page cursor");
    }
    seen.add(cursor);
  }
  throw new Error("Dashboard list has too many pages");
}

/** One dashboard with its definition. */
export async function getDashboard(org: string, project: string, id: string): Promise<Dashboard> {
  const { data, error } = await api.GET("/api/v1/projects/{project}/dashboards/{id}", {
    params: { path: { project: projectRef(org, project), id } },
  });
  if (error) {
    throw error;
  }
  if (!data) {
    throw new Error("Empty dashboard response");
  }
  return data;
}

/** Creates a dashboard. Its body is `{name, description?, definition}`. */
export async function createDashboard(
  org: string,
  project: string,
  body: CreateDashboard,
): Promise<Dashboard> {
  const { data, error } = await api.POST("/api/v1/projects/{project}/dashboards", {
    params: { path: { project: projectRef(org, project) } },
    body,
  });
  if (error) {
    throw error;
  }
  if (!data) {
    throw new Error("Empty dashboard response");
  }
  return data;
}

/** Updates a dashboard. `body.version` is the version the caller read. */
export async function updateDashboard(
  org: string,
  project: string,
  id: string,
  body: UpdateDashboard,
): Promise<Dashboard> {
  const { data, error } = await api.PATCH("/api/v1/projects/{project}/dashboards/{id}", {
    params: { path: { project: projectRef(org, project), id } },
    body,
  });
  if (error) {
    throw error;
  }
  if (!data) {
    throw new Error("Empty dashboard response");
  }
  return data;
}

/** Deletes a dashboard. */
export async function deleteDashboard(org: string, project: string, id: string): Promise<void> {
  const { error } = await api.DELETE("/api/v1/projects/{project}/dashboards/{id}", {
    params: { path: { project: projectRef(org, project), id } },
  });
  if (error) {
    throw error;
  }
}

/** The project's stored Overview, or null while it shows the built-in preset. */
export async function getOverview(org: string, project: string): Promise<Dashboard | null> {
  const { data, error, response } = await api.GET(
    "/api/v1/projects/{project}/dashboards/overview",
    { params: { path: { project: projectRef(org, project) } } },
  );
  if (error) {
    // Without a stored Overview the server answers 404: the preset shows instead.
    if (response.status === 404) {
      return null;
    }
    throw error;
  }
  if (!data) {
    throw new Error("Empty dashboard response");
  }
  return data;
}

/** Saves the project's Overview (PUT `…/dashboards/overview`). */
export async function saveOverview(
  org: string,
  project: string,
  body: SaveOverview,
): Promise<Dashboard> {
  const { data, error } = await api.PUT("/api/v1/projects/{project}/dashboards/overview", {
    params: { path: { project: projectRef(org, project) } },
    body,
  });
  if (error) {
    throw error;
  }
  if (!data) {
    throw new Error("Empty dashboard response");
  }
  return data;
}

/** Deletes the project's stored Overview (DELETE `…/dashboards/overview`). */
export async function resetOverview(org: string, project: string): Promise<void> {
  const { error } = await api.DELETE("/api/v1/projects/{project}/dashboards/overview", {
    params: { path: { project: projectRef(org, project) } },
  });
  if (error) {
    throw error;
  }
}
