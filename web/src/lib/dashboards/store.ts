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

/** The dashboards API, as one object of functions. */
export type DashboardStore = {
  list(): Promise<DashboardSummary[]>;
  get(id: string): Promise<Dashboard>;
  create(body: CreateDashboard): Promise<Dashboard>;
  /** `version` is the version the caller read. */
  update(id: string, body: UpdateDashboard): Promise<Dashboard>;
  remove(id: string): Promise<void>;
  /** The project's stored Overview, or null while it shows the built-in preset. */
  getOverview(): Promise<Dashboard | null>;
  /** PUT `…/dashboards/overview`. */
  saveOverview(body: SaveOverview): Promise<Dashboard>;
  /** DELETE `…/dashboards/overview`. */
  resetOverview(): Promise<void>;
};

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

/** The dashboards API, read page by page until `next_cursor` is null. */
export function apiStore(org: string, project: string): DashboardStore {
  const path = { project: projectRef(org, project) };
  return {
    async list() {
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
    },
    async get(id) {
      const { data, error } = await api.GET("/api/v1/projects/{project}/dashboards/{id}", {
        params: { path: { project: path.project, id } },
      });
      if (error) {
        throw error;
      }
      if (!data) {
        throw new Error("Empty dashboard response");
      }
      return data;
    },
    async create(body) {
      const { data, error } = await api.POST("/api/v1/projects/{project}/dashboards", {
        params: { path },
        body,
      });
      if (error) {
        throw error;
      }
      if (!data) {
        throw new Error("Empty dashboard response");
      }
      return data;
    },
    async update(id, body) {
      const { data, error } = await api.PATCH("/api/v1/projects/{project}/dashboards/{id}", {
        params: { path: { project: path.project, id } },
        body,
      });
      if (error) {
        throw error;
      }
      if (!data) {
        throw new Error("Empty dashboard response");
      }
      return data;
    },
    async remove(id) {
      const { error } = await api.DELETE("/api/v1/projects/{project}/dashboards/{id}", {
        params: { path: { project: path.project, id } },
      });
      if (error) {
        throw error;
      }
    },
    async getOverview() {
      const { data, error, response } = await api.GET(
        "/api/v1/projects/{project}/dashboards/overview",
        { params: { path } },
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
    },
    async saveOverview(body) {
      const { data, error } = await api.PUT("/api/v1/projects/{project}/dashboards/overview", {
        params: { path },
        body,
      });
      if (error) {
        throw error;
      }
      if (!data) {
        throw new Error("Empty dashboard response");
      }
      return data;
    },
    async resetOverview() {
      const { error } = await api.DELETE("/api/v1/projects/{project}/dashboards/overview", {
        params: { path },
      });
      if (error) {
        throw error;
      }
    },
  };
}
