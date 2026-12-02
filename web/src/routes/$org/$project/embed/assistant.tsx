import { createFileRoute, notFound } from "@tanstack/react-router";
import { useEffect } from "react";
import { projectRef } from "@/api/project-ref";
import { AssistantPanel } from "@/components/assistant/assistant-panel";
import { useProject } from "@/components/shell/project-context";
import { setCurrentConversation } from "@/lib/assistant/panel";
import { isEmbedMode } from "@/lib/embed";

type EmbedAssistantSearch = {
  conversation?: string;
};

function parseEmbedAssistantSearch(search: Record<string, unknown>): EmbedAssistantSearch {
  const conversation =
    typeof search.conversation === "string" &&
    search.conversation.length > 0 &&
    search.conversation.length <= 100
      ? search.conversation
      : undefined;
  return conversation === undefined ? {} : { conversation };
}

export const Route = createFileRoute("/$org/$project/embed/assistant")({
  validateSearch: (search) => parseEmbedAssistantSearch(search),
  beforeLoad: ({ params, search }) => {
    if (!isEmbedMode()) {
      throw notFound();
    }
    if (search.conversation !== undefined) {
      setCurrentConversation(projectRef(params.org, params.project), search.conversation);
    }
  },
  component: EmbedAssistantPage,
});

function EmbedAssistantPage() {
  const { ref } = useProject();
  const { conversation } = Route.useSearch();

  useEffect(() => {
    if (conversation !== undefined) {
      setCurrentConversation(ref, conversation);
    }
  }, [ref, conversation]);

  return (
    <div className="flex h-full min-h-0 w-full flex-col">
      <AssistantPanel key={ref} layout="embed" />
    </div>
  );
}
