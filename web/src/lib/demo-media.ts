import { useEffect, useState } from "react";

export type DemoObjectUrl =
  | { state: "loading" }
  | { state: "ready"; url: string; blob: Blob }
  | { state: "failed" };

/** `data:<mime>[;<param>…];base64,<payload>`; parameters such as `codecs=…` are allowed. */
const DATA_URL = /^data:([^;,]+)(?:;[^;,]*)*;base64,(.*)$/is;

/** The bytes of a `data:<mime>;base64,<payload>` URL as a Blob of that MIME type; `undefined` for any other shape or bad base64. */
export function dataUrlToBlob(src: string): Blob | undefined {
  const match = DATA_URL.exec(src);
  if (!match) {
    return undefined;
  }
  const type = match[1] ?? "";
  const payload = match[2] ?? "";
  let binary: string;
  try {
    binary = atob(payload);
  } catch {
    return undefined;
  }
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return new Blob([bytes], { type });
}

/**
 * `src` (a Demo org media API URL or a `data:` URL) as a `blob:` object URL and its Blob (D-C-35): a `data:` URL
 * is decoded with `dataUrlToBlob`, anything else is fetched with the global (wrapped) `fetch`.
 * A non-ok answer, a fetch error or an undecodable `data:` URL is `failed`. The URL is revoked
 * when `src` changes or the component unmounts; a load still running then is aborted and its
 * result dropped.
 */
export function useDemoObjectUrl(src: string): DemoObjectUrl {
  const [media, setMedia] = useState<DemoObjectUrl>({ state: "loading" });

  useEffect(() => {
    setMedia({ state: "loading" });
    const controller = new AbortController();
    let url: string | undefined;

    const load = async () => {
      if (src.startsWith("data:")) {
        const blob = dataUrlToBlob(src);
        if (blob === undefined) {
          setMedia({ state: "failed" });
          return;
        }
        url = URL.createObjectURL(blob);
        setMedia({ state: "ready", url, blob });
        return;
      }
      try {
        const response = await fetch(src, { signal: controller.signal });
        if (controller.signal.aborted) {
          return;
        }
        if (!response.ok) {
          setMedia({ state: "failed" });
          return;
        }
        const blob = await response.blob();
        if (controller.signal.aborted) {
          return;
        }
        url = URL.createObjectURL(blob);
        setMedia({ state: "ready", url, blob });
      } catch {
        if (!controller.signal.aborted) {
          setMedia({ state: "failed" });
        }
      }
    };
    void load();

    return () => {
      controller.abort();
      if (url !== undefined) {
        URL.revokeObjectURL(url);
      }
    };
  }, [src]);

  return media;
}
