import { ExternalLink } from "lucide-react";
import { Button } from "@/components/ui/button";

/**
 * Links to the instance's upgrade page; renders nothing when the instance sets no URL.
 * `label` defaults to "Upgrade"; the banner and the Plan page pass "Manage plan" on a plan
 * with overage (D-P-76).
 */
export function UpgradeButton({
  url,
  label = "Upgrade",
}: {
  url: string | undefined;
  label?: string;
}) {
  if (url === undefined) {
    return null;
  }
  return (
    <Button asChild size="sm" variant="outline">
      <a href={url} target="_blank" rel="noopener noreferrer">
        {label}
        <ExternalLink aria-hidden="true" />
      </a>
    </Button>
  );
}
