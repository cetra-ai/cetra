import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Schema } from "@/api/types";
import { MediaView } from "@/components/payload/media-view";
import { ProjectProvider } from "@/components/shell/project-context";
import projectFixture from "../../../../fixtures/api/static/project.json";

const originalCreate = URL.createObjectURL;
const originalRevoke = URL.revokeObjectURL;

beforeEach(() => {
  URL.createObjectURL = vi.fn(() => "blob:demo-1");
  URL.revokeObjectURL = vi.fn();
});

afterEach(() => {
  URL.createObjectURL = originalCreate;
  URL.revokeObjectURL = originalRevoke;
  vi.unstubAllGlobals();
});

it("shows a dropped chip with the size in megabytes", () => {
  render(
    <MediaView
      part={{ type: "uri", uri: "cetra:dropped", reason: "too_large", size: 32_000_000 }}
      projectRef="acme/bot"
    />,
  );
  expect(screen.getByText("Media dropped at ingest (too large, 32 MB)")).toBeInTheDocument();
});

it("does not load an external url until Load is clicked", () => {
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "https://example.com/a.png",
        modality: "image",
        mime_type: "image/png",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(document.querySelector("img")).toBeNull();
  expect(screen.getByText("https://example.com/a.png")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Load" }));
  expect(document.querySelector("img")).toHaveAttribute("src", "https://example.com/a.png");
});

it("renders a blob image from a data url without showing the base64", () => {
  render(
    <MediaView
      part={{ type: "blob", content: "AAAA", mime_type: "image/png", modality: "image" }}
      projectRef="acme/bot"
    />,
  );
  expect(document.querySelector("img")).toHaveAttribute("src", "data:image/png;base64,AAAA");
  expect(screen.queryByText("AAAA")).not.toBeInTheDocument();
});

it.each(["HTTPS://example.com/a.png", "//example.com/a.png"])(
  "does not load %s until Load is clicked",
  (uri) => {
    render(
      <MediaView
        part={{ type: "uri", uri, modality: "image", mime_type: "image/png" }}
        projectRef="acme/bot"
      />,
    );
    expect(document.querySelector("img")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Load" }));
    expect(document.querySelector("img")).toHaveAttribute("src", uri);
  },
);

it.each(["javascript:alert(1)", "ftp://example.com/a.png", "a.png", "data:text/html,<b>x</b>"])(
  "never loads or links %s",
  (uri) => {
    render(
      <MediaView
        part={{ type: "uri", uri, modality: "image", mime_type: "image/png" }}
        projectRef="acme/bot"
      />,
    );
    expect(document.querySelector("img")).toBeNull();
    expect(screen.queryByRole("button", { name: "Load" })).not.toBeInTheDocument();
    expect(screen.queryByRole("link")).not.toBeInTheDocument();
  },
);

it("renders an inline data image from a uri part", () => {
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "data:image/png;base64,AAAA",
        modality: "image",
        mime_type: "image/png",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(document.querySelector("img")).toHaveAttribute("src", "data:image/png;base64,AAAA");
});

it("renders a stored image through the API", () => {
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "media://497790947d466676",
        modality: "image",
        mime_type: "image/png",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(document.querySelector("img")).toHaveAttribute(
    "src",
    "/api/v1/projects/acme%2Fbot/media/497790947d466676",
  );
});

it("renders a blob audio in the player with its transcript", () => {
  render(
    <MediaView
      part={{
        type: "blob",
        content: "AAAA",
        mime_type: "audio/wav",
        modality: "audio",
        transcript: "Hello there",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(screen.getByRole("button", { name: "Play" })).toBeInTheDocument();
  expect(screen.getByText("Hello there")).toBeInTheDocument();
  expect(document.querySelector("audio[controls]")).toBeNull();
});

it("keeps the transcript of a dropped audio", () => {
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "cetra:dropped",
        reason: "too_large",
        size: 32_000_000,
        mime_type: "audio/wav",
        modality: "audio",
        transcript: "Dropped words",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(screen.getByText("Media dropped at ingest (too large, 32 MB)")).toBeInTheDocument();
  expect(screen.getByText("Dropped words")).toBeInTheDocument();
});

it("an external audio loads the player without a waveform after Load", () => {
  const constructed = vi.fn();
  vi.stubGlobal(
    "AudioContext",
    class {
      constructor() {
        constructed();
      }
    },
  );
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "https://example.com/a.wav",
        modality: "audio",
        mime_type: "audio/wav",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(screen.queryByRole("button", { name: "Play" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Load" }));
  expect(screen.getByRole("button", { name: "Play" })).toBeInTheDocument();
  expect(document.querySelector("audio")).toHaveAttribute("src", "https://example.com/a.wav");
  expect(constructed).not.toHaveBeenCalled();
  vi.unstubAllGlobals();
});

it("shows the transcript of an image under it", () => {
  render(
    <MediaView
      part={{
        type: "blob",
        content: "AAAA",
        mime_type: "image/png",
        modality: "image",
        transcript: "A caption",
      }}
      projectRef="acme/bot"
    />,
  );
  expect(document.querySelector("img")).toHaveAttribute("src", "data:image/png;base64,AAAA");
  expect(screen.getByText("A caption")).toBeInTheDocument();
});

it("plays a Demo inline audio from a blob url", () => {
  render(
    <MediaView
      part={{ type: "uri", uri: "data:audio/wav;base64,UklGRg==", modality: "audio" }}
      projectRef="demo/voice-desk"
    />,
  );
  expect(document.querySelector("audio")).toHaveAttribute("src", "blob:demo-1");
});

it("shows a Demo stored image from a blob url once the mocks answer", async () => {
  vi.stubGlobal(
    "fetch",
    vi.fn<typeof fetch>(async () => new Response(new Uint8Array([1, 2, 3]), { status: 200 })),
  );
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "media://497790947d466676",
        modality: "image",
        mime_type: "image/png",
      }}
      projectRef="demo/support-bot"
    />,
  );
  await waitFor(() => expect(document.querySelector("img")).toHaveAttribute("src", "blob:demo-1"));
});

it("uses the project of the context for a Demo part without a projectRef", () => {
  render(
    <ProjectProvider
      value={{
        org: "demo",
        project: "voice-desk",
        ref: "demo/voice-desk",
        data: projectFixture as Schema<"Project">,
      }}
    >
      <MediaView
        part={{ type: "uri", uri: "data:audio/wav;base64,UklGRg==", modality: "audio" }}
      />
    </ProjectProvider>,
  );
  expect(document.querySelector("audio")).toHaveAttribute("src", "blob:demo-1");
});

it("keeps the direct src of an inline image outside the Demo org", () => {
  render(
    <MediaView
      part={{
        type: "uri",
        uri: "data:image/png;base64,AAAA",
        modality: "image",
        mime_type: "image/png",
      }}
      projectRef="acme/support-bot"
    />,
  );
  expect(document.querySelector("img")).toHaveAttribute("src", "data:image/png;base64,AAAA");
});
