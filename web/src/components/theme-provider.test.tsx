import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DENSITY_STORAGE_KEY,
  PALETTE_STORAGE_KEY,
  THEME_STORAGE_KEY,
  ThemeProvider,
  useRowHeight,
  useTheme,
} from "@/components/theme-provider";
import { resetEmbedModeForTests } from "@/lib/embed";
import { setPrefersDark } from "@/test/match-media";

function SchemeHarness() {
  const { resolvedTheme, setTheme } = useTheme();
  return (
    <>
      <button type="button" onClick={() => setTheme("light")}>
        light
      </button>
      <button type="button" onClick={() => setTheme("system")}>
        system
      </button>
      <span>{resolvedTheme}</span>
    </>
  );
}

function Harness({ next = "light" }: { next?: "light" | "dark" }) {
  const { setTheme, theme } = useTheme();
  return (
    <button type="button" onClick={() => setTheme(next)}>
      {theme}
    </button>
  );
}

function renderProvider(next?: "light" | "dark") {
  return render(
    <ThemeProvider>
      <Harness next={next} />
    </ThemeProvider>,
  );
}

describe("ThemeProvider", () => {
  it("defaults to dark and does not follow a light system preference", () => {
    setPrefersDark(false);
    renderProvider();
    expect(screen.getByRole("button")).toHaveTextContent("dark");
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement).not.toHaveClass("light");
  });

  it("resolves to dark with empty storage when the system prefers light", () => {
    localStorage.clear();
    setPrefersDark(false);
    renderProvider();
    expect(screen.getByRole("button")).toHaveTextContent("dark");
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement.style.colorScheme).toBe("dark");
  });

  it("stores light and restores it on the next mount", async () => {
    const user = userEvent.setup();
    const first = renderProvider();
    await user.click(screen.getByRole("button", { name: "dark" }));
    expect(document.documentElement).toHaveClass("light");
    expect(document.documentElement).not.toHaveClass("dark");
    expect(document.documentElement.style.colorScheme).toBe("light");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");

    first.unmount();
    renderProvider();
    expect(screen.getByRole("button", { name: "light" })).toBeInTheDocument();
    expect(document.documentElement).toHaveClass("light");
    expect(document.documentElement.style.colorScheme).toBe("light");
  });

  it("follows scheme changes only while the theme is system", async () => {
    const user = userEvent.setup();
    setPrefersDark(false);
    render(
      <ThemeProvider>
        <SchemeHarness />
      </ThemeProvider>,
    );
    expect(document.documentElement).toHaveClass("dark");

    act(() => {
      setPrefersDark(true);
    });
    expect(document.documentElement).toHaveClass("dark");

    await user.click(screen.getByRole("button", { name: "system" }));
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement.style.colorScheme).toBe("dark");

    act(() => {
      setPrefersDark(false);
    });
    expect(document.documentElement).toHaveClass("light");

    await user.click(screen.getByRole("button", { name: "light" }));
    act(() => {
      setPrefersDark(true);
    });
    expect(document.documentElement).toHaveClass("light");
  });

  it("reads the current scheme when returning to system", async () => {
    const user = userEvent.setup();
    setPrefersDark(false);
    render(
      <ThemeProvider>
        <SchemeHarness />
      </ThemeProvider>,
    );
    await user.click(screen.getByRole("button", { name: "light" }));
    expect(document.documentElement).toHaveClass("light");

    setPrefersDark(true, false);
    await user.click(screen.getByRole("button", { name: "system" }));
    expect(screen.getByText("dark")).toBeInTheDocument();
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement).not.toHaveClass("light");
  });

  it("treats an unknown stored value as dark", () => {
    localStorage.setItem(THEME_STORAGE_KEY, "nope");
    setPrefersDark(false);
    renderProvider();
    expect(screen.getByRole("button")).toHaveTextContent("dark");
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement).not.toHaveClass("light");
  });

  it("falls back to the default when localStorage throws", () => {
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("denied");
    });
    setPrefersDark(false);
    expect(() => renderProvider()).not.toThrow();
    expect(screen.getByRole("button")).toHaveTextContent("dark");
    expect(document.documentElement).toHaveClass("dark");
  });
});

function DensityHarness() {
  const { density, setDensity } = useTheme();
  const rowHeight = useRowHeight();
  return (
    <>
      <span data-testid="row-height">{rowHeight}</span>
      <button type="button" onClick={() => setDensity("compact")}>
        compact
      </button>
      <button type="button" onClick={() => setDensity("default")}>
        default
      </button>
      <button type="button" onClick={() => setDensity("comfortable")}>
        comfortable
      </button>
      <span data-testid="density-value">{density}</span>
    </>
  );
}

describe("ThemeProvider density", () => {
  beforeEach(() => {
    delete document.documentElement.dataset.density;
  });

  it("defaults to default (34px) and sets no density attribute", () => {
    render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    expect(screen.getByTestId("density-value")).toHaveTextContent("default");
    expect(screen.getByTestId("row-height")).toHaveTextContent("34");
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBeNull();
  });

  it("switches to compact (28px), comfortable (40px), and back to default (34px)", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "compact" }));
    expect(document.documentElement.dataset.density).toBe("compact");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("compact");
    expect(screen.getByTestId("density-value")).toHaveTextContent("compact");
    expect(screen.getByTestId("row-height")).toHaveTextContent("28");

    await user.click(screen.getByRole("button", { name: "comfortable" }));
    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("comfortable");
    expect(screen.getByTestId("density-value")).toHaveTextContent("comfortable");
    expect(screen.getByTestId("row-height")).toHaveTextContent("40");

    await user.click(screen.getByRole("button", { name: "default" }));
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("default");
    expect(screen.getByTestId("density-value")).toHaveTextContent("default");
    expect(screen.getByTestId("row-height")).toHaveTextContent("34");
  });

  it("reads a stored density on start and ignores an unknown value", () => {
    localStorage.setItem(DENSITY_STORAGE_KEY, "comfortable");
    const { unmount } = render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    expect(screen.getByTestId("density-value")).toHaveTextContent("comfortable");
    expect(screen.getByTestId("row-height")).toHaveTextContent("40");
    expect(document.documentElement.dataset.density).toBe("comfortable");
    unmount();

    localStorage.setItem(DENSITY_STORAGE_KEY, "huge");
    render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    expect(screen.getByTestId("density-value")).toHaveTextContent("default");
    expect(screen.getByTestId("row-height")).toHaveTextContent("34");
  });
});

function PaletteHarness() {
  const { palette, setPalette } = useTheme();
  return (
    <>
      <span data-testid="palette-value">{palette}</span>
      <button type="button" onClick={() => setPalette("linear")}>
        linear
      </button>
      <button type="button" onClick={() => setPalette("obsidian")}>
        obsidian
      </button>
    </>
  );
}

describe("ThemeProvider palette", () => {
  beforeEach(() => {
    delete document.documentElement.dataset.palette;
  });

  it("defaults to obsidian with no data-palette attribute and ignores unknown stored values", async () => {
    const user = userEvent.setup();
    localStorage.setItem(PALETTE_STORAGE_KEY, "github");
    render(
      <ThemeProvider>
        <PaletteHarness />
      </ThemeProvider>,
    );
    expect(screen.getByTestId("palette-value")).toHaveTextContent("obsidian");
    expect(document.documentElement.dataset.palette).toBeUndefined();

    await user.click(screen.getByRole("button", { name: "linear" }));
    expect(document.documentElement.dataset.palette).toBe("linear");
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBe("linear");

    await user.click(screen.getByRole("button", { name: "obsidian" }));
    expect(document.documentElement.dataset.palette).toBeUndefined();
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBe("obsidian");
  });
});

function EmbedHarness() {
  const { theme, palette, density, setTheme, setPalette, setDensity } = useTheme();
  return (
    <div>
      <span data-testid="values">{`${theme}:${palette}:${density}`}</span>
      <button
        type="button"
        onClick={() => {
          setTheme("system");
          setPalette("linear");
          setDensity("compact");
        }}
      >
        mutate
      </button>
    </div>
  );
}

describe("ThemeProvider embed mode", () => {
  afterEach(() => {
    resetEmbedModeForTests();
    delete document.documentElement.dataset.palette;
    delete document.documentElement.dataset.density;
  });

  it("forces dark/obsidian/compact in embed mode even when localStorage has light/linear/comfortable", async () => {
    const user = userEvent.setup();
    localStorage.setItem(THEME_STORAGE_KEY, "light");
    localStorage.setItem(PALETTE_STORAGE_KEY, "linear");
    localStorage.setItem(DENSITY_STORAGE_KEY, "comfortable");
    resetEmbedModeForTests(true);

    render(
      <ThemeProvider>
        <EmbedHarness />
      </ThemeProvider>,
    );

    expect(screen.getByTestId("values")).toHaveTextContent("dark:obsidian:compact");
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement).not.toHaveClass("light");
    expect(document.documentElement.dataset.palette).toBeUndefined();
    expect(document.documentElement.dataset.density).toBe("compact");

    await user.click(screen.getByRole("button", { name: "mutate" }));
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBe("linear");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("comfortable");
  });
});
