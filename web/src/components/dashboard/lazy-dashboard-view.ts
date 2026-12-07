import { type ComponentType, lazy } from "react";
import type { DashboardSearch } from "@/lib/search/dashboard";

export type DashboardViewProps = {
  search: DashboardSearch;
  dashboardId?: string;
  active: boolean;
};

let loadedView: ComponentType<DashboardViewProps> | null = null;
let pendingLoad: Promise<ComponentType<DashboardViewProps>> | null = null;

/**
 * Loads `DashboardView` (and its Recharts/D3 chunk) on demand. Dashboard route loaders await this
 * so the view mounts synchronously on navigation, while non-dashboard routes (like the Hero trace
 * embed) never download or parse charting code.
 */
export function loadDashboardView(): Promise<ComponentType<DashboardViewProps>> {
  if (loadedView) {
    return Promise.resolve(loadedView);
  }
  if (!pendingLoad) {
    pendingLoad = import("./dashboard-view").then((mod) => {
      loadedView = mod.DashboardView;
      return mod.DashboardView;
    });
  }
  return pendingLoad;
}

export function getLoadedDashboardView(): ComponentType<DashboardViewProps> | null {
  return loadedView;
}

export const LazyDashboardView = lazy(async () => ({ default: await loadDashboardView() }));
