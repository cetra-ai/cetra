import { useState } from "react";
import type { Schema } from "@/api/types";
import { AudioPlayer, MediaWithTranscript } from "@/components/payload/audio-player";
import { MediaChip } from "@/components/payload/media-chip";
import { useOptionalProject } from "@/components/shell/project-context";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { useDemoObjectUrl } from "@/lib/demo-media";
import { isDemoProjectRef } from "@/lib/demo-org";
import { classifyMedia } from "@/lib/media";

export function MediaView({
  part,
  projectRef,
}: {
  part: Schema<"UriPart"> | Schema<"BlobPart">;
  projectRef?: string;
}) {
  const mime = typeof part.mime_type === "string" ? part.mime_type : undefined;
  const modality = typeof part.modality === "string" ? part.modality : undefined;
  const transcript = typeof part.transcript === "string" ? part.transcript : undefined;
  return (
    <MediaWithTranscript transcript={transcript}>
      <MediaBody part={part} mime={mime} modality={modality} projectRef={projectRef} />
    </MediaWithTranscript>
  );
}

function MediaBody({
  part,
  mime,
  modality,
  projectRef,
}: {
  part: Schema<"UriPart"> | Schema<"BlobPart">;
  mime: string | undefined;
  modality: string | undefined;
  projectRef?: string;
}) {
  const project = useOptionalProject();
  const ref = projectRef ?? project?.ref;
  if (isDemoProjectRef(ref)) {
    const media = demoMediaSource(part, ref);
    if (media && (isImage(modality, mime) || isAudio(modality, mime))) {
      return (
        <DemoMedia
          key={media.src}
          src={media.src}
          uri={media.uri}
          mime={mime}
          audio={!isImage(modality, mime)}
        />
      );
    }
  }
  if (part.type === "blob") {
    const src = blobUrl(part);
    if (isImage(modality, mime)) return <ImageMedia src={src} />;
    if (isAudio(modality, mime)) {
      return <AudioPlayer key={src} src={src} mimeType={mime} waveform />;
    }
    return <MediaChip uri={src} mimeType={mime} projectRef={projectRef} />;
  }
  const source = classifyMedia(projectRef, part.uri);
  if (source.kind === "dropped") {
    return <p className="text-caption text-muted-foreground">{droppedLabel(part.size)}</p>;
  }
  if (source.kind === "external") {
    return <ExternalMedia uri={source.url} mime={mime} modality={modality} />;
  }
  if (source.kind === "stored" || source.kind === "inline") {
    if (isImage(modality, mime)) return <ImageMedia src={source.url} />;
    if (isAudio(modality, mime)) {
      return <AudioPlayer key={source.url} src={source.url} mimeType={mime} waveform />;
    }
  }
  return <MediaChip uri={part.uri} mimeType={mime} projectRef={projectRef} />;
}

/** A Demo org image or audio, shown from a `blob:` URL once loaded (D-C-35). */
function DemoMedia({
  src,
  uri,
  mime,
  audio,
}: {
  src: string;
  uri: string;
  mime: string | undefined;
  audio: boolean;
}) {
  const media = useDemoObjectUrl(src);
  if (media.state === "loading") {
    return <span className="text-caption text-muted-foreground">Loading media…</span>;
  }
  if (media.state === "failed") {
    return <MediaChip uri={uri} mimeType={mime} />;
  }
  // The binary's CSP refuses `fetch(blob:)` (`connect-src`), so the waveform is drawn only on the dev server.
  return audio ? (
    <AudioPlayer key={media.url} src={media.url} mimeType={mime} waveform={import.meta.env.DEV} />
  ) : (
    <ImageMedia src={media.url} />
  );
}

/** What a Demo org part loads through the mocks: a blob part's data URL, or a stored or inline URI. */
function demoMediaSource(
  part: Schema<"UriPart"> | Schema<"BlobPart">,
  ref: string | undefined,
): { src: string; uri: string } | undefined {
  if (part.type === "blob") {
    const src = blobUrl(part);
    return { src, uri: src };
  }
  const source = classifyMedia(ref, part.uri);
  if (source.kind === "stored" || source.kind === "inline") {
    return { src: source.url, uri: part.uri };
  }
  return undefined;
}

function ExternalMedia({ uri, mime, modality }: { uri: string; mime?: string; modality?: string }) {
  const [loaded, setLoaded] = useState(false);
  if (!loaded) {
    return (
      <span className="inline-flex items-center gap-2 rounded bg-muted px-1 text-caption text-muted-foreground">
        <span className="break-all">{uri}</span>
        <button type="button" className="text-foreground" onClick={() => setLoaded(true)}>
          Load
        </button>
      </span>
    );
  }
  if (isImage(modality, mime)) return <ImageMedia src={uri} />;
  if (isAudio(modality, mime)) {
    return <AudioPlayer key={uri} src={uri} mimeType={mime} waveform={false} />;
  }
  return <MediaChip uri={uri} mimeType={mime} />;
}

function ImageMedia({ src }: { src: string }) {
  return (
    <Dialog>
      <DialogTrigger asChild>
        <button type="button" className="block" aria-label="Expand image">
          <img alt="" src={src} loading="lazy" className="max-h-40 max-w-60 object-contain" />
        </button>
      </DialogTrigger>
      <DialogContent className="sm:max-w-[min(90vw,64rem)]">
        <DialogHeader>
          <DialogTitle className="sr-only">Image</DialogTitle>
          <DialogDescription className="sr-only">Full size image</DialogDescription>
        </DialogHeader>
        <img alt="" src={src} className="max-h-[80vh] max-w-full object-contain" />
      </DialogContent>
    </Dialog>
  );
}

function blobUrl(part: Schema<"BlobPart">): string {
  const mime =
    typeof part.mime_type === "string" && part.mime_type.length > 0
      ? part.mime_type
      : "application/octet-stream";
  return `data:${mime};base64,${part.content}`;
}

function isImage(modality: string | undefined, mime: string | undefined): boolean {
  if (modality === "image") return true;
  return typeof mime === "string" && mime.startsWith("image/");
}

function isAudio(modality: string | undefined, mime: string | undefined): boolean {
  if (modality === "audio") return true;
  return typeof mime === "string" && mime.startsWith("audio/");
}

function droppedLabel(size: unknown): string {
  if (typeof size !== "number" || !Number.isFinite(size)) {
    return "Media dropped at ingest (too large)";
  }
  return `Media dropped at ingest (too large, ${megabytes(size)} MB)`;
}

function megabytes(bytes: number): string {
  const mb = bytes / 1_000_000;
  return mb >= 10 ? mb.toFixed(0) : mb.toFixed(1);
}
