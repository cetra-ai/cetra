import type { Schema } from "@/api/types";
import { StatusPill } from "@/components/settings/status-pill";

/** The rule's state; a disabled rule shows "Disabled" whatever its state. */
export function StateBadge({ state, enabled }: { state: Schema<"AlertState">; enabled: boolean }) {
  if (!enabled) {
    return <StatusPill tone="unset">Disabled</StatusPill>;
  }
  switch (state) {
    case "firing":
      return <StatusPill tone="error">Firing</StatusPill>;
    case "ok":
      return <StatusPill tone="ok">OK</StatusPill>;
    case "no_data":
      return <StatusPill tone="unset">No data</StatusPill>;
  }
}
