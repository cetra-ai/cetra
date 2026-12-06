import { useState } from "react";
import { FormError } from "@/components/form/form-error";
import { SubmitButton } from "@/components/form/submit-button";
import { TextField } from "@/components/form/text-field";
import { useProject } from "@/components/shell/project-context";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { SLUG_FIXED_MESSAGE, useProjectRename } from "@/lib/project-rename";

/** The first screen's name area for a project admin (D-FR-3), decided by the traces page. */
export interface Naming {
  /** The inline name and slug form; else the name with the Rename button. */
  form: boolean;
  /** Show `SLUG_FIXED_MESSAGE` under the name: a slug save was refused during this visit. */
  fixedNotice: boolean;
  /** Called when the form's slug save is refused with `slug fixed`. */
  onSlugFixed: () => void;
}

export const SLUG_HINT_COMMAND = "Running this command or creating a key fixes the project's slug.";
export const SLUG_HINT_KEY = "Creating a key fixes the project's slug.";

/** Needs the project context. */
export function ProjectName({ naming }: { naming: Naming }) {
  if (naming.form) {
    return <NameForm onSlugFixed={naming.onSlugFixed} />;
  }
  return <RenameRow fixedNotice={naming.fixedNotice} />;
}

function NameForm({ onSlugFixed }: { onSlugFixed: () => void }) {
  const rename = useProjectRename({
    slugChangeable: true,
    target: "/$org/$project/traces",
    onSlugFixed,
  });

  return (
    <form
      aria-label="Project name"
      className="flex flex-col gap-2"
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        rename.submit();
      }}
    >
      <div className="grid gap-2 sm:grid-cols-2">
        <TextField
          id="first-screen-name"
          label="Name"
          value={rename.name}
          required
          maxLength={100}
          error={rename.nameError}
          disabled={rename.pending}
          onChange={rename.setName}
        />
        <TextField
          id="first-screen-slug"
          label="Slug"
          value={rename.slug}
          required
          maxLength={48}
          error={rename.slugError}
          disabled={rename.pending}
          onChange={rename.setSlug}
        />
      </div>
      <div className="flex items-center gap-3">
        <SubmitButton pending={rename.pending} disabled={!rename.dirty} variant="outline">
          Save
        </SubmitButton>
        {rename.saved && !rename.dirty ? (
          <p role="status" className="text-body text-muted-foreground">
            Saved
          </p>
        ) : null}
      </div>
      <FormError message={rename.error} />
    </form>
  );
}

function RenameRow({ fixedNotice }: { fixedNotice: boolean }) {
  const { data } = useProject();
  const [open, setOpen] = useState(false);

  return (
    <div className="flex flex-col gap-1">
      <p className="text-body text-muted-foreground">
        Project: <span className="font-medium text-foreground">{data.name}</span>{" "}
        <Button
          type="button"
          variant="link"
          className="h-auto p-0"
          onClick={() => {
            setOpen(true);
          }}
        >
          Rename
        </Button>
      </p>
      {fixedNotice ? (
        <p role="alert" className="text-body text-destructive">
          {SLUG_FIXED_MESSAGE}
        </p>
      ) : null}
      <RenameDialog
        open={open}
        onOpenChange={(next) => {
          setOpen(next);
        }}
      />
    </div>
  );
}

function RenameDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      {open ? (
        <RenameForm
          onDone={() => {
            onOpenChange(false);
          }}
        />
      ) : null}
    </Dialog>
  );
}

function RenameForm({ onDone }: { onDone: () => void }) {
  const { data } = useProject();
  // Decided when the dialog opens: a refetch while it is open does not remove the slug field.
  const [slugAtOpen] = useState(data.slug_changeable === true);
  const rename = useProjectRename({
    slugChangeable: slugAtOpen,
    target: "/$org/$project/traces",
    onSaved: onDone,
  });

  return (
    <DialogContent
      showCloseButton={!rename.pending}
      // A close while the save runs would unmount the form, and its callbacks would not run.
      onEscapeKeyDown={(event) => {
        if (rename.pending) {
          event.preventDefault();
        }
      }}
      onInteractOutside={(event) => {
        if (rename.pending) {
          event.preventDefault();
        }
      }}
    >
      <DialogHeader>
        <DialogTitle>Rename project</DialogTitle>
        <DialogDescription>
          {rename.slugEditable
            ? "The name shows across cetra. The slug is part of every URL of this project; it can change until an API key is created for it."
            : "The name shows across cetra."}
        </DialogDescription>
      </DialogHeader>
      <form
        id="rename-project"
        noValidate
        className="flex flex-col gap-3"
        onSubmit={(event) => {
          event.preventDefault();
          rename.submit();
        }}
      >
        <TextField
          id="rename-project-name"
          label="Name"
          value={rename.name}
          required
          maxLength={100}
          error={rename.nameError}
          disabled={rename.pending}
          onChange={rename.setName}
        />
        {rename.slugEditable ? (
          <TextField
            id="rename-project-slug"
            label="Slug"
            value={rename.slug}
            required
            maxLength={48}
            error={rename.slugError}
            disabled={rename.pending}
            onChange={rename.setSlug}
          />
        ) : null}
        <FormError message={rename.error} />
      </form>
      <DialogFooter>
        <Button type="button" variant="outline" disabled={rename.pending} onClick={onDone}>
          Cancel
        </Button>
        <SubmitButton form="rename-project" pending={rename.pending} disabled={!rename.dirty}>
          Save
        </SubmitButton>
      </DialogFooter>
    </DialogContent>
  );
}
