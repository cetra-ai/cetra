import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import { ChevronLeft } from "lucide-react";
import { useState } from "react";
import { $api } from "@/api/client";
import { problemMessage, problemOf } from "@/api/problem";
import { projectRef } from "@/api/project-ref";
import { invalidatePrompt, removePrompt } from "@/api/queries-prompts";
import type { Schema } from "@/api/types";
import { BACK_LINK_CLASS, BackLink } from "@/components/back-link";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { DisabledReason } from "@/components/disabled-reason";
import { LabelChip } from "@/components/prompts/label-chip";
import { useProject } from "@/components/shell/project-context";
import { TopBarCrumb } from "@/components/shell/top-bar-slot";
import { TypeToConfirmDialog } from "@/components/type-to-confirm-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { LABEL_FORBIDDEN_TEXT, PROTECTED_REASON, VIEWER_REASON } from "@/lib/prompts";

/** The version picker's value for "the latest version". */
export const LATEST = "latest";
/** The picker's last option, which loads the next page of versions instead of choosing one. */
export const LOAD_MORE = "load-more";

const FALLBACK_DELETE = "Could not delete the prompt.";
const FALLBACK_REMOVE = "Could not remove the label.";

/**
 * The message of a failed write. A `403` on a write that touched a protected label gets the fixed
 * `forbidden` text; any other failure shows the problem's own message.
 */
function writeMessage(
  error: unknown,
  forbidden: string | undefined,
  fallback: string,
): string | undefined {
  if (error === null || error === undefined) {
    return undefined;
  }
  return problemOf(error)?.status === 403 && forbidden !== undefined
    ? forbidden
    : problemMessage(error, fallback);
}

/**
 * The prompt page's header: back link, name, type, the version picker, the labels of the version
 * shown (removable), the description and the delete action.
 */
export function PromptHeader({
  prompt,
  shown,
  versions,
  hasNextPage,
  labels,
  canManage,
  canProtect,
  protectedLabels,
  onChooseVersion,
}: {
  prompt: Schema<"Prompt">;
  /** The version shown. */
  shown: number;
  /** The loaded versions, newest first. */
  versions: Schema<"PromptVersion">[];
  hasNextPage: boolean;
  /** The labels of the version shown, `latest` included. */
  labels: string[];
  canManage: boolean;
  canProtect: boolean;
  protectedLabels: string[];
  /** Called with `LATEST`, `LOAD_MORE` or a version number as text. */
  onChooseVersion: (value: string) => void;
}) {
  const { org, project } = useProject();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [removing, setRemoving] = useState<string | undefined>();
  const [deleting, setDeleting] = useState(false);
  const removeLabel = $api.useMutation(
    "delete",
    "/api/v1/projects/{project}/prompts/{prompt}/labels/{label}",
  );
  const deletePrompt = $api.useMutation("delete", "/api/v1/projects/{project}/prompts/{prompt}");

  const latest = prompt.latest_version;
  const pickerValue = shown === latest ? LATEST : String(shown);
  // A version shown from the URL that is not among the loaded pages still shows in the picker.
  const unloaded =
    shown !== latest && !versions.some((item) => item.version === shown) ? shown : undefined;

  function closeRemove() {
    setRemoving(undefined);
    removeLabel.reset();
  }

  function confirmRemove() {
    if (removing === undefined) {
      return;
    }
    removeLabel.mutate(
      {
        params: {
          path: { project: projectRef(org, project), prompt: prompt.name, label: removing },
        },
      },
      {
        onSuccess: () => {
          invalidatePrompt(queryClient, org, project, prompt.name);
          closeRemove();
        },
      },
    );
  }

  function confirmDelete() {
    deletePrompt.mutate(
      { params: { path: { project: projectRef(org, project), prompt: prompt.name } } },
      {
        onSuccess: () => {
          // Leave the page first: removing the cache while it is mounted refetches the deleted
          // prompt, and that copy would be served when the name is opened again.
          void navigate({ to: "/$org/$project/prompts", params: { org, project } }).then(() =>
            removePrompt(queryClient, org, project, prompt.name),
          );
        },
      },
    );
  }

  return (
    <header className="flex min-h-9 flex-wrap items-center gap-2 border-b border-border/75 bg-surface/45 px-3 py-1.5">
      <nav aria-label="Prompt" className="flex min-w-0 items-center gap-1.5">
        <BackLink
          fallback={
            <Link
              to="/$org/$project/prompts"
              params={{ org, project }}
              aria-label="Back to prompts"
              className={BACK_LINK_CLASS}
            >
              <ChevronLeft aria-hidden="true" className="size-3.5" />
              Prompts
            </Link>
          }
        />
        <span aria-hidden="true" className="text-muted-foreground/60">
          /
        </span>
        <h2 className="truncate text-ui font-medium">{prompt.name}</h2>
        <TopBarCrumb>
          <span className="max-w-64 truncate text-body font-medium">{prompt.name}</span>
        </TopBarCrumb>
      </nav>
      <Badge variant="outline">{prompt.type === "chat" ? "Chat" : "Text"}</Badge>
      <div className="ml-auto flex flex-wrap items-center gap-1.5">
        <Select value={pickerValue} onValueChange={onChooseVersion}>
          <SelectTrigger
            aria-label="Version"
            size="sm"
            className="w-fit border-border/50 bg-foreground/[0.04] font-mono text-body"
          >
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value={LATEST}>{`Latest (v${latest})`}</SelectItem>
            {versions
              .filter((item) => item.version !== latest)
              .map((item) => (
                <SelectItem key={item.version} value={String(item.version)}>
                  {`v${item.version}`}
                </SelectItem>
              ))}
            {unloaded !== undefined ? (
              <SelectItem value={String(unloaded)}>{`v${unloaded}`}</SelectItem>
            ) : null}
            {hasNextPage ? <SelectItem value={LOAD_MORE}>Load more versions…</SelectItem> : null}
          </SelectContent>
        </Select>
        <Button
          asChild
          variant="outline"
          size="sm"
          className="font-normal text-foreground/80 hover:text-foreground"
        >
          <Link
            to="/$org/$project/playground"
            params={{ org, project }}
            search={{ prompt: prompt.name, version: shown }}
          >
            Open in playground
          </Link>
        </Button>
        <DisabledReason reason={canManage ? undefined : VIEWER_REASON}>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="border-status-error/25 font-normal text-status-error/85 hover:border-status-error/45 hover:bg-status-error/10 hover:text-status-error"
            disabled={!canManage}
            onClick={() => {
              setDeleting(true);
            }}
          >
            Delete prompt
          </Button>
        </DisabledReason>
      </div>
      {prompt.description ? (
        <p className="w-full text-body text-muted-foreground">{prompt.description}</p>
      ) : null}
      <fieldset
        aria-label={`Labels of v${shown}`}
        className="m-0 flex min-w-0 flex-wrap gap-1.5 border-0 p-0"
      >
        {labels.map((label) =>
          label === "latest" ? (
            <Badge
              key={label}
              variant="outline"
              className="border-border/75 bg-muted/60 font-normal text-foreground/85"
            >
              latest
            </Badge>
          ) : (
            <LabelChip
              key={label}
              label={label}
              protectedLabel={protectedLabels.includes(label)}
              canTouch={canManage && (canProtect || !protectedLabels.includes(label))}
              onRemove={() => {
                setRemoving(label);
              }}
            />
          ),
        )}
      </fieldset>

      <ConfirmDialog
        open={removing !== undefined}
        onOpenChange={(open) => {
          if (!open) {
            closeRemove();
          }
        }}
        title={`Remove label ${removing ?? ""}?`}
        description={`The label stops pointing at v${shown}. The version itself is kept.`}
        confirmLabel="Remove label"
        destructive
        pending={removeLabel.isPending}
        error={writeMessage(
          removeLabel.error,
          // Only a protected label is the project admins' to move (D-V-10).
          protectedLabels.includes(removing ?? "") ? LABEL_FORBIDDEN_TEXT : undefined,
          FALLBACK_REMOVE,
        )}
        onConfirm={confirmRemove}
      />
      <TypeToConfirmDialog
        open={deleting}
        onOpenChange={(open) => {
          if (!open) {
            setDeleting(false);
            deletePrompt.reset();
          }
        }}
        title="Delete prompt?"
        description="The prompt, all its versions, its labels and their history are deleted. This cannot be undone."
        expected={prompt.name}
        inputLabel={`Type the prompt name "${prompt.name}" to confirm`}
        confirmLabel="Delete prompt"
        pending={deletePrompt.isPending}
        error={writeMessage(
          deletePrompt.error,
          // A prompt with a protected label is deleted by project admins only (D-V-10).
          prompt.labels.some((item) => protectedLabels.includes(item.label))
            ? PROTECTED_REASON
            : undefined,
          FALLBACK_DELETE,
        )}
        onConfirm={confirmDelete}
      />
    </header>
  );
}
