import { useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { $api } from "@/api/client";
import { problemMessage, problemOf } from "@/api/problem";
import { projectRef } from "@/api/project-ref";
import { apiKeysInit, apiKeysKey } from "@/api/queries-settings";
import type { Schema } from "@/api/types";
import { CopyButton } from "@/components/copy-button";
import { FormError } from "@/components/form/form-error";
import { TextField } from "@/components/form/text-field";
import { API_KEY_NOTE } from "@/components/onboarding/snippets";
import { Button } from "@/components/ui/button";

/** D-FR-4: the key area of Manual setup, for project admins. Calls `onCreated` with a key it creates. */
export function KeyInPlace({
  org,
  project,
  created,
  onCreated,
  slugHint,
}: {
  org: string;
  project: string;
  /** The key it created earlier, held by the caller. Shown instead of the button. */
  created: string | undefined;
  onCreated: (secret: string) => void;
  /** Shown above the button while the project's slug can still change (D-FR-6). */
  slugHint?: string;
}) {
  const queryClient = useQueryClient();
  // The same call and cache entry as Settings (`apiKeysInit`): the first page is all it reads.
  const keys = $api.useInfiniteQuery(
    "get",
    "/api/v1/projects/{project}/api-keys",
    apiKeysInit(org, project),
    {
      pageParamName: "cursor",
      initialPageParam: null,
      getNextPageParam: (page) => page.next_cursor ?? undefined,
    },
  );
  const listed = keys.data?.pages[0]?.data ?? [];
  // gcTime 0: the response holds the secret (D-L-5). onSuccess in the hook options, as setup does.
  const create = $api.useMutation("post", "/api/v1/projects/{project}/api-keys", {
    gcTime: 0,
    onSuccess: (response) => {
      onCreated(response.secret);
      create.reset();
      void queryClient.invalidateQueries({ queryKey: apiKeysKey(org, project) });
    },
  });

  if (created !== undefined) {
    return <SecretKeyField secret={created} />;
  }
  if (keys.isPending) {
    return null;
  }
  const settingsLink = (
    <Link
      to="/$org/$project/settings/api-keys"
      params={{ org, project }}
      className="underline underline-offset-4"
    >
      {API_KEY_NOTE}
    </Link>
  );
  if (keys.isError) {
    return <p className="text-body text-muted-foreground">{settingsLink}</p>;
  }
  if (hasActiveKey(listed, Date.now())) {
    return (
      <p className="text-body text-muted-foreground">
        This project has a key; it was shown once. Create another in{" "}
        <Link
          to="/$org/$project/settings/api-keys"
          params={{ org, project }}
          className="underline underline-offset-4"
        >
          Settings → API keys
        </Link>
      </p>
    );
  }
  const formError = create.error
    ? problemOf(create.error)?.status === 403
      ? "Only project admins can create keys."
      : problemMessage(create.error, "Could not create the key.")
    : undefined;
  return (
    <div className="flex flex-col gap-2">
      {slugHint ? <p className="text-caption text-muted-foreground">{slugHint}</p> : null}
      <Button
        type="button"
        className="w-fit"
        disabled={create.isPending}
        onClick={() => {
          create.mutate({
            params: { path: { project: projectRef(org, project) } },
            body: { kind: "secret", name: "First run", scopes: ["ingest"] },
          });
        }}
      >
        Create a secret key
      </Button>
      <FormError message={formError} />
    </div>
  );
}

/** A secret key that is neither revoked (the list omits those) nor expired. */
export function hasActiveKey(keys: Schema<"ApiKey">[], now: number): boolean {
  return keys.some(
    (key) =>
      key.kind === "secret" && (key.expires_at === undefined || Date.parse(key.expires_at) > now),
  );
}

/** The read-only key field, its copy button and the one-time line (shared with the setup secret). */
export function SecretKeyField({ secret }: { secret: string }) {
  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-end gap-2">
        <div className="min-w-0 flex-1">
          <TextField
            id="first-run-secret"
            label="Secret key"
            value={secret}
            onChange={() => {}}
            readOnly
          />
        </div>
        <CopyButton value={secret} label="secret key" />
      </div>
      <p className="text-body text-muted-foreground">Copy it now. You won't see it again.</p>
    </div>
  );
}
