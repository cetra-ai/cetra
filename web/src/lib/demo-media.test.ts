import { renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { dataUrlToBlob, useDemoObjectUrl } from "@/lib/demo-media";

const originalCreate = URL.createObjectURL;
const originalRevoke = URL.revokeObjectURL;
const API_URL = "/api/v1/projects/demo%2Fsupport-bot/media/abc";

beforeEach(() => {
  URL.createObjectURL = vi.fn(() => "blob:demo-1");
  URL.revokeObjectURL = vi.fn();
});

afterEach(() => {
  URL.createObjectURL = originalCreate;
  URL.revokeObjectURL = originalRevoke;
  vi.unstubAllGlobals();
});

describe("dataUrlToBlob", () => {
  it("decodes base64 into a Blob of the MIME type", async () => {
    const blob = dataUrlToBlob("data:audio/wav;base64,UklGRg==");
    expect(blob?.type).toBe("audio/wav");
    expect(blob?.size).toBe(4);
    const bytes = await blob?.arrayBuffer();
    expect(bytes && new Uint8Array(bytes)).toEqual(new Uint8Array([0x52, 0x49, 0x46, 0x46]));
  });

  it("accepts MIME parameters and an uppercase BASE64", () => {
    expect(dataUrlToBlob("data:audio/wav;codecs=1;BASE64,UklGRg==")?.size).toBe(4);
  });

  it.each([
    "data:image/png,abc",
    "data:;base64,AAAA",
    "data:audio/wav;base64,@@@",
    "https://example.com/a.wav",
  ])("is undefined for %s", (src) => {
    expect(dataUrlToBlob(src)).toBeUndefined();
  });
});

describe("useDemoObjectUrl", () => {
  it("is ready with the created URL for a data URL, without fetching", () => {
    const fetchSpy = vi.fn<typeof fetch>();
    vi.stubGlobal("fetch", fetchSpy);
    const { result } = renderHook(() => useDemoObjectUrl("data:audio/wav;base64,UklGRg=="));
    expect(result.current).toEqual({ state: "ready", url: "blob:demo-1", blob: expect.any(Blob) });
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("keeps the decoded bytes of a data URL in the Blob", async () => {
    const { result } = renderHook(() => useDemoObjectUrl("data:audio/wav;base64,UklGRg=="));
    const media = result.current;
    expect(media.state).toBe("ready");
    if (media.state !== "ready") return;
    expect(media.blob.type).toBe("audio/wav");
    expect(new Uint8Array(await media.blob.arrayBuffer())).toEqual(
      new Uint8Array([0x52, 0x49, 0x46, 0x46]),
    );
  });

  it("is failed for an undecodable data URL", () => {
    const { result } = renderHook(() => useDemoObjectUrl("data:audio/wav;base64,@@@"));
    expect(result.current).toEqual({ state: "failed" });
  });

  it("is ready for an API URL answered 200 with bytes", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn<typeof fetch>(async () => new Response(new Uint8Array([1, 2, 3]), { status: 200 })),
    );
    const { result } = renderHook(() => useDemoObjectUrl(API_URL));
    await waitFor(() =>
      expect(result.current).toEqual({
        state: "ready",
        url: "blob:demo-1",
        blob: expect.any(Blob),
      }),
    );
  });

  it("is failed for an API URL answered 404", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn<typeof fetch>(async () => new Response("", { status: 404 })),
    );
    const { result } = renderHook(() => useDemoObjectUrl(API_URL));
    await waitFor(() => expect(result.current).toEqual({ state: "failed" }));
  });

  it("is failed when the fetch rejects", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn<typeof fetch>(async () => {
        throw new TypeError("network");
      }),
    );
    const { result } = renderHook(() => useDemoObjectUrl(API_URL));
    await waitFor(() => expect(result.current).toEqual({ state: "failed" }));
  });

  it("revokes the created URL on unmount", () => {
    const { unmount } = renderHook(() => useDemoObjectUrl("data:audio/wav;base64,UklGRg=="));
    unmount();
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:demo-1");
  });

  it("revokes the old URL when src changes to another data URL", () => {
    URL.createObjectURL = vi
      .fn<typeof URL.createObjectURL>()
      .mockReturnValueOnce("blob:demo-1")
      .mockReturnValueOnce("blob:demo-2");
    const { result, rerender } = renderHook(({ src }: { src: string }) => useDemoObjectUrl(src), {
      initialProps: { src: "data:audio/wav;base64,UklGRg==" },
    });
    expect(result.current).toEqual({ state: "ready", url: "blob:demo-1", blob: expect.any(Blob) });

    rerender({ src: "data:audio/wav;base64,AAAA" });
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:demo-1");
    expect(result.current).toEqual({ state: "ready", url: "blob:demo-2", blob: expect.any(Blob) });
  });

  it("aborts a running fetch when src changes, and drops its result", async () => {
    const signals: AbortSignal[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn<typeof fetch>(async (_input, init) => {
        if (init?.signal) {
          signals.push(init.signal);
        }
        // The first load stays pending until it is aborted.
        return new Promise<Response>(() => {});
      }),
    );
    const { result, rerender } = renderHook(({ src }: { src: string }) => useDemoObjectUrl(src), {
      initialProps: { src: API_URL },
    });
    expect(result.current).toEqual({ state: "loading" });

    rerender({ src: "data:audio/wav;base64,UklGRg==" });
    expect(signals[0]?.aborted).toBe(true);
    expect(result.current).toEqual({ state: "ready", url: "blob:demo-1", blob: expect.any(Blob) });
  });
});
