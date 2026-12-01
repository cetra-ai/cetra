import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DENSITY_STORAGE_KEY,
  PALETTE_STORAGE_KEY,
  THEME_STORAGE_KEY,
  ThemeProvider,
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
  return (
    <button type="button" onClick={() => setDensity("comfortable")}>
      {density}
    </button>
  );
}

describe("ThemeProvider density", () => {
  beforeEach(() => {
    delete document.documentElement.dataset.density;
  });

  it("defaults to compact and sets no density attribute", () => {
    render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    expect(screen.getByRole("button")).toHaveTextContent("compact");
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBeNull();
  });

  it("marks comfortable on the page and stores it", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    await user.click(screen.getByRole("button", { name: "compact" }));
    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("comfortable");
    expect(screen.getByRole("button")).toHaveTextContent("comfortable");
  });

  it("reads a stored density on start and ignores an unknown value", () => {
    localStorage.setItem(DENSITY_STORAGE_KEY, "comfortable");
    const { unmount } = render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    expect(screen.getByRole("button")).toHaveTextContent("comfortable");
    expect(document.documentElement.dataset.density).toBe("comfortable");
    unmount();

    localStorage.setItem(DENSITY_STORAGE_KEY, "huge");
    render(
      <ThemeProvider>
        <DensityHarness />
      </ThemeProvider>,
    );
    expect(screen.getByRole("button")).toHaveTextContent("compact");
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
          setTheme("light");
          setPalette("nord");
          setDensity("comfortable");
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

  it("forces dark/github/compact in embed mode even when localStorage has light/nord/comfortable", async () => {
    const user = userEvent.setup();
    localStorage.setItem(THEME_STORAGE_KEY, "light");
    localStorage.setItem(PALETTE_STORAGE_KEY, "nord");
    localStorage.setItem(DENSITY_STORAGE_KEY, "comfortable");
    resetEmbedModeForTests(true);

    render(
      <ThemeProvider>
        <EmbedHarness />
      </ThemeProvider>,
    );

    expect(screen.getByTestId("values")).toHaveTextContent("dark:github:compact");
    expect(document.documentElement).toHaveClass("dark");
    expect(document.documentElement).not.toHaveClass("light");
    expect(document.documentElement.dataset.palette).toBeUndefined();
    expect(document.documentElement.dataset.density).toBeUndefined();

    await user.click(screen.getByRole("button", { name: "mutate" }));
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBe("nord");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("comfortable");
  });
});
