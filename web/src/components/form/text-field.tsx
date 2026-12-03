import { Input } from "@/components/ui/input";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupInput,
  InputGroupText,
} from "@/components/ui/input-group";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/cn";

export function TextField({
  id,
  label,
  value,
  onChange,
  type = "text",
  error,
  description,
  autoComplete,
  required,
  disabled,
  readOnly,
  maxLength,
  placeholder,
  unit,
  inputMode,
  min,
  max,
  step,
  list,
  inputClassName,
}: {
  id: string;
  label: string;
  value: string;
  onChange: (value: string) => void;
  type?: "text" | "email" | "password" | "number" | "date";
  error?: string;
  description?: string;
  autoComplete?: string;
  required?: boolean;
  disabled?: boolean;
  readOnly?: boolean;
  maxLength?: number;
  placeholder?: string;
  /** Shown after the input, for example `days` or `USD per 1M tokens`. */
  unit?: string;
  inputMode?: "numeric" | "decimal" | "text";
  min?: number;
  max?: number;
  step?: number;
  /** The id of a `<datalist>` of suggestions. */
  list?: string;
  /** Optional width or layout classes for the input (or its InputGroup when `unit` is set). */
  inputClassName?: string;
}) {
  const describedBy = [description ? `${id}-description` : null, error ? `${id}-error` : null]
    .filter((item): item is string => item !== null)
    .join(" ");
  const sharedProps = {
    id,
    name: id,
    type,
    value,
    onChange: (event: React.ChangeEvent<HTMLInputElement>) => {
      onChange(event.target.value);
    },
    "aria-invalid": error ? (true as const) : undefined,
    "aria-describedby": describedBy.length > 0 ? describedBy : undefined,
    autoComplete,
    required,
    disabled,
    readOnly,
    maxLength,
    placeholder,
    inputMode,
    min,
    max,
    step,
    list,
  };
  const readOnlySurface = readOnly
    ? "bg-muted/40 border-border/50 cursor-default dark:bg-muted/40"
    : undefined;
  const readOnlyText = readOnly ? "read-only:text-muted-foreground cursor-default" : undefined;

  return (
    <div className="flex flex-col gap-1.5">
      <Label htmlFor={id}>{label}</Label>
      {unit === undefined ? (
        <Input
          {...sharedProps}
          className={
            readOnly || inputClassName
              ? cn(readOnlySurface, readOnlyText, inputClassName)
              : undefined
          }
        />
      ) : (
        <InputGroup
          data-disabled={disabled ? "true" : undefined}
          className={cn(readOnlySurface ?? "bg-background", inputClassName)}
        >
          <InputGroupInput {...sharedProps} className={readOnlyText} />
          <InputGroupAddon align="inline-end">
            <InputGroupText>{unit}</InputGroupText>
          </InputGroupAddon>
        </InputGroup>
      )}
      {description ? (
        <p id={`${id}-description`} className="text-caption text-muted-foreground">
          {description}
        </p>
      ) : null}
      {error ? (
        <p id={`${id}-error`} className="text-caption text-destructive">
          {error}
        </p>
      ) : null}
    </div>
  );
}
