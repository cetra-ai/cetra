import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import type { ReactNode } from "react";
import { authConfigQuery } from "@/api/auth";
import { meQuery } from "@/api/queries";
import { TopBarDemo } from "@/components/shell/top-bar-slot";

/**
 * The read-only notice in the demo org (D187), shown by the org layout to a viewer of the demo org.
 * Its link leads to the visitor's own org, or to a way to create one. Renders nothing elsewhere.
 */
export function DemoBanner({ org }: { org: string }) {
  const { data: me } = useQuery(meQuery);
  const { data: config } = useQuery(authConfigQuery);
  const membership = me?.orgs.find((entry) => entry.slug === org);
  if (!me || !membership?.demo || membership.role !== "viewer") {
    return null;
  }
  const hasOwnOrg = me.orgs.some((entry) => !entry.demo);
  const createUrl = config?.org_create_url;
  let action: ReactNode = null;
  if (hasOwnOrg) {
    action = <Link to="/">Send your own traces</Link>;
  } else if (createUrl) {
    action = (
      <a href={createUrl} target="_blank" rel="noopener noreferrer">
        Send your own traces
      </a>
    );
  } else if (config?.org_create_allowed === true) {
    action = <Link to="/setup/workspace">Send your own traces</Link>;
  }
  return (
    <TopBarDemo>
      <div
        role="status"
        aria-label="Demo"
        title="You're exploring the cetra demo, read-only."
        className="inline-flex h-6 shrink-0 items-center gap-1.5 rounded-full border border-primary/25 bg-primary/10 px-2.5 text-caption text-primary"
      >
        <span aria-hidden="true" className="size-1.5 rounded-full bg-primary" />
        <span className="font-medium">Demo</span>
        <span className="sr-only">: You&apos;re exploring the cetra demo, read-only.</span>
        {action === null ? null : (
          <>
            <span aria-hidden="true" className="opacity-50">
              ·
            </span>
            <span className="font-medium hover:underline">{action}</span>
          </>
        )}
      </div>
    </TopBarDemo>
  );
}
