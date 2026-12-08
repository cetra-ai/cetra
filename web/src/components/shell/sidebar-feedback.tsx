import { MessageSquarePlus } from "lucide-react";
import { useState } from "react";
import { FeedbackDialog } from "@/components/shell/feedback-dialog";
import { SidebarMenuButton, SidebarMenuItem } from "@/components/ui/sidebar";

/**
 * The sidebar footer's Feedback entry: opens the inline feedback dialog (Cloud) or outbound
 * GitHub/contact links (self-hosted). Collapsed, it shows the icon with a tooltip.
 */
export function SidebarFeedback() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <SidebarMenuItem>
        <SidebarMenuButton tooltip="Feedback" onClick={() => setOpen(true)}>
          <MessageSquarePlus aria-hidden="true" />
          <span>Feedback</span>
        </SidebarMenuButton>
      </SidebarMenuItem>
      <FeedbackDialog open={open} onOpenChange={setOpen} />
    </>
  );
}
