import { CircleCheck, Loader2 } from "lucide-react";
import { WAITING_LINE } from "@/components/onboarding/snippets";

/**
 * The live status under "Send your first trace": a spinner while the page polls for the
 * first trace, a check once it arrived. The setup screen and the traces page share it.
 */
export function WaitingLine({ received = false }: { received?: boolean }) {
  return received ? (
    <p role="status" className="flex items-center gap-2 text-body">
      <CircleCheck aria-hidden="true" className="size-4" />
      First trace received
    </p>
  ) : (
    <p role="status" className="flex items-center gap-2 text-body text-muted-foreground">
      <Loader2 aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
      {WAITING_LINE}
    </p>
  );
}
