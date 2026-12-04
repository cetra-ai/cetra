import { Moon, Sun } from "lucide-react";
import {
  applyPalette,
  type Density,
  type Palette,
  readStoredPalette,
  type Theme,
  useTheme,
} from "@/components/theme-provider";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { track } from "@/lib/analytics";

const OPTIONS = [
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
  { value: "system", label: "System" },
] as const satisfies ReadonlyArray<{ value: Theme; label: string }>;

export const PALETTE_OPTIONS = [
  { value: "obsidian", label: "Obsidian Teal", group: "theme" },
  { value: "linear", label: "Linear Mono", group: "theme" },
  { value: "warm", label: "Warm Graphite", group: "theme" },
  { value: "slate", label: "Deep Slate", group: "theme" },
  { value: "colorblind", label: "Colour-blind", group: "accessibility" },
  { value: "contrast", label: "High contrast", group: "accessibility" },
] as const satisfies ReadonlyArray<{
  value: Palette;
  label: string;
  group: "theme" | "accessibility";
}>;

export const DENSITY_OPTIONS = [
  { value: "compact", label: "Compact" },
  { value: "default", label: "Default" },
  { value: "comfortable", label: "Comfortable" },
] as const satisfies ReadonlyArray<{ value: Density; label: string }>;

/**
 * `onOpenChange` for a menu that holds `ThemeMenuItems`. Closing without a pick restores the
 * saved palette. A pick saves synchronously before the menu closes, so storage is up to date here.
 */
export function restoreSavedPaletteOnClose(open: boolean): void {
  if (!open) {
    applyPalette(readStoredPalette());
  }
}

/** A pick applies at once and leaves the menu open, so the options can be tried in turn. */
function keepMenuOpen(event: Event): void {
  event.preventDefault();
}

/** Theme, palette and density radio groups. Works in a menu or in a submenu. */
export function ThemeMenuItems() {
  const { theme, setTheme, palette, setPalette, density, setDensity } = useTheme();
  const paletteItem = (option: (typeof PALETTE_OPTIONS)[number]) => (
    <DropdownMenuRadioItem
      key={option.value}
      value={option.value}
      onSelect={keepMenuOpen}
      onFocus={() => {
        // Radix focuses items on hover and arrow keys: preview only, do not save.
        applyPalette(option.value);
      }}
    >
      {option.label}
    </DropdownMenuRadioItem>
  );

  return (
    <>
      <DropdownMenuRadioGroup
        value={theme}
        onValueChange={(value) => {
          track({ name: "theme.changed", properties: { theme: value as Theme } });
          setTheme(value as Theme);
        }}
      >
        {OPTIONS.map((option) => (
          <DropdownMenuRadioItem key={option.value} value={option.value} onSelect={keepMenuOpen}>
            {option.label}
          </DropdownMenuRadioItem>
        ))}
      </DropdownMenuRadioGroup>
      <DropdownMenuSeparator />
      <DropdownMenuLabel className="text-caption text-muted-foreground">Density</DropdownMenuLabel>
      <DropdownMenuRadioGroup
        value={density}
        onValueChange={(value) => {
          setDensity(value as Density);
        }}
      >
        {DENSITY_OPTIONS.map((option) => (
          <DropdownMenuRadioItem key={option.value} value={option.value} onSelect={keepMenuOpen}>
            {option.label}
          </DropdownMenuRadioItem>
        ))}
      </DropdownMenuRadioGroup>
      <DropdownMenuSeparator />
      <DropdownMenuLabel className="text-caption text-muted-foreground">Palette</DropdownMenuLabel>
      <DropdownMenuRadioGroup
        value={palette}
        onValueChange={(value) => {
          setPalette(value as Palette);
        }}
      >
        {PALETTE_OPTIONS.filter((option) => option.group === "theme").map(paletteItem)}
        <DropdownMenuSeparator />
        <DropdownMenuLabel className="text-caption text-muted-foreground">
          Accessibility
        </DropdownMenuLabel>
        {PALETTE_OPTIONS.filter((option) => option.group === "accessibility").map(paletteItem)}
      </DropdownMenuRadioGroup>
    </>
  );
}

export function ThemeToggle() {
  const { resolvedTheme } = useTheme();
  const Icon = resolvedTheme === "dark" ? Moon : Sun;

  return (
    <DropdownMenu onOpenChange={restoreSavedPaletteOnClose}>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="icon" aria-label="Theme">
          <Icon />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-48">
        <ThemeMenuItems />
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
