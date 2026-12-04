import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { $api } from "@/api/client";
import { fieldErrors, problemMessage, problemOf } from "@/api/problem";
import { projectListOptions, projectQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { useProject } from "@/components/shell/project-context";
import { removeProjectReads } from "@/lib/deletions";
import { projectSlugError } from "@/lib/project-slug";

/** The page a slug change moves to, under the new slug (D-FR-6). */
export type RenameTarget = "/$org/$project/settings/general" | "/$org/$project/traces";

export const SLUG_FIXED_MESSAGE =
  "The slug can no longer change: an API key was created for this project.";

/** The name and slug inputs of a project, and their save (D-FR-6). */
export interface ProjectRename {
  name: string;
  setName: (value: string) => void;
  /** The client check once the name was edited, else the server's. */
  nameError: string | undefined;
  slug: string;
  setSlug: (value: string) => void;
  slugError: string | undefined;
  /** `slugChangeable`, and no `slug fixed` refusal since. Only then is a slug sent. */
  slugEditable: boolean;
  /** True once the server refused a slug change because a key now exists. */
  slugFixed: boolean;
  /** A message for the whole form. */
  error: string | undefined;
  dirty: boolean;
  invalid: boolean;
  pending: boolean;
  saved: boolean;
  /** Validates, then sends what changed; calls `onSaved` on success. */
  submit: () => void;
}

export function useProjectRename({
  slugChangeable,
  target,
  onSaved,
  onSlugFixed,
}: {
  /** Whether to offer the slug; the caller decides from `slug_changeable`. */
  slugChangeable: boolean;
  target: RenameTarget;
  /** Called on success, before a slug change navigates. */
  onSaved?: () => void;
  /** Called when the server refuses the slug because a key now exists. */
  onSlugFixed?: () => void;
}): ProjectRename {
  const { org, project, ref, data } = useProject();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const mutation = $api.useMutation("patch", "/api/v1/projects/{project}");
  const [name, setNameValue] = useState(data.name);
  const [touched, setTouched] = useState(false);
  const [serverError, setServerError] = useState<string | undefined>();
  const [slug, setSlugValue] = useState(data.slug);
  const [slugTouched, setSlugTouched] = useState(false);
  const [slugServerError, setSlugServerError] = useState<string | undefined>();
  const [slugFixed, setSlugFixed] = useState(false);
  const [error, setError] = useState<string | undefined>();
  const [saved, setSaved] = useState(false);

  const slugEditable = slugChangeable && !slugFixed;
  const trimmed = name.trim();
  const clientError = trimmed.length === 0 ? "Enter a name." : undefined;
  const nextSlug = slug.trim();
  const slugClientError = slugEditable ? projectSlugError(nextSlug) : undefined;
  const nameDirty = trimmed !== data.name;
  const slugDirty = slugEditable && nextSlug !== data.slug;
  const invalid = clientError !== undefined || slugClientError !== undefined;

  function submit() {
    setSaved(false);
    setError(undefined);
    setServerError(undefined);
    setSlugServerError(undefined);
    mutation.reset();
    if (invalid) {
      setTouched(true);
      setSlugTouched(true);
      return;
    }
    const body: Schema<"UpdateProjectRequest"> = {};
    if (nameDirty) {
      body.name = trimmed;
    }
    if (slugDirty) {
      body.slug = nextSlug;
    }
    mutation.mutate(
      { params: { path: { project: ref } }, body },
      {
        onSuccess: async () => {
          setSaved(true);
          onSaved?.();
          if (body.slug === undefined) {
            void queryClient.invalidateQueries({ queryKey: projectQuery(org, project).queryKey });
            void queryClient.invalidateQueries({ queryKey: projectListOptions(org).queryKey });
            return;
          }
          // Navigate first: the project layout holds a suspense query on the old key, so it must
          // not refetch the old ref (the same order as the delete flow).
          await navigate({
            to: target,
            params: { org, project: body.slug },
            replace: true,
            ignoreBlocker: true,
          });
          queryClient.removeQueries({ queryKey: projectQuery(org, project).queryKey });
          removeProjectReads(queryClient, ref);
          void queryClient.invalidateQueries({ queryKey: projectListOptions(org).queryKey });
        },
        onError: (caught) => {
          const fields = fieldErrors(caught);
          const problem = problemOf(caught);
          if (fields.name !== undefined) {
            setServerError(fields.name);
            return;
          }
          if (problem?.detail === "slug taken") {
            setSlugServerError("This slug is taken.");
            return;
          }
          if (problem?.detail === "slug fixed") {
            setSlugFixed(true);
            setSlugValue(data.slug);
            setError(SLUG_FIXED_MESSAGE);
            onSlugFixed?.();
            void queryClient.invalidateQueries({ queryKey: projectQuery(org, project).queryKey });
            return;
          }
          if (fields.slug !== undefined) {
            setSlugServerError(fields.slug);
            return;
          }
          if (problem?.status === 403) {
            setError("Only project admins can change these settings.");
            return;
          }
          setError(problemMessage(caught, "Could not save the project."));
        },
      },
    );
  }

  return {
    name,
    setName: (value) => {
      setNameValue(value);
      setTouched(true);
      setSaved(false);
      setServerError(undefined);
    },
    nameError: (touched ? clientError : undefined) ?? serverError,
    slug,
    setSlug: (value) => {
      setSlugValue(value);
      setSlugTouched(true);
      setSaved(false);
      setSlugServerError(undefined);
    },
    slugError: (slugTouched ? slugClientError : undefined) ?? slugServerError,
    slugEditable,
    slugFixed,
    error,
    dirty: nameDirty || slugDirty,
    invalid,
    pending: mutation.isPending,
    saved,
    submit,
  };
}
