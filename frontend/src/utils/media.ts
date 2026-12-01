/**
 * File kinds with a dedicated viewer, fed from `/api/files/raw` (native decoders, no extra deps).
 * Kept in sync with `VIEWER_EXTS` in `backend/src/files.rs`.
 */
export type MediaKind = 'image' | 'video' | 'audio' | 'pdf' | 'font' | 'archive' | 'sheet';

const KINDS: Record<string, MediaKind> = { pdf: 'pdf' };
for (const e of ['png', 'jpg', 'jpeg', 'jfif', 'pjpeg', 'gif', 'webp', 'avif', 'bmp', 'ico', 'apng']) KINDS[e] = 'image';
for (const e of ['mp4', 'm4v', 'webm', 'ogv', 'mov']) KINDS[e] = 'video';
for (const e of ['mp3', 'wav', 'ogg', 'oga', 'flac', 'm4a', 'aac', 'opus']) KINDS[e] = 'audio';
for (const e of ['ttf', 'otf', 'woff', 'woff2']) KINDS[e] = 'font';
for (const e of [
  'zip', 'jar', 'war', 'ear', 'aar', 'apk', 'aab', 'ipa', 'xpi', 'docx', 'pptx', 'odt',
  'ods', 'odp', 'epub', 'nupkg', 'vsix', 'whl', 'appx', 'msix', 'kmz', '3mf',
])
  KINDS[e] = 'archive';
for (const e of ['xlsx', 'xlsm', 'xltx', 'xltm']) KINDS[e] = 'sheet';

const ext = (path: string) => {
  const name = path.slice(path.replace(/\\/g, '/').lastIndexOf('/') + 1);
  const dot = name.lastIndexOf('.');
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : '';
};

export const mediaKind = (path: string): MediaKind | null => KINDS[ext(path)] ?? null;

export const isSvgPath = (path: string) => ext(path) === 'svg';

/** Delimited text that gets a table preview in the editor. */
export const isCsvPath = (path: string) => ['csv', 'tsv', 'tab'].includes(ext(path));

/** Versioned URL: the backend marks it immutable, so revisits come from the webview cache. */
export const rawUrl = (path: string, version?: number) =>
  `/api/files/raw?path=${encodeURIComponent(path)}${version ? `&v=${version}` : ''}`;

/** Bytes of one diff side: the working tree streams from `/api/files/raw`, anything else from git. */
export const blobUrl = (b: { rev: string; path: string; version?: number }) =>
  b.rev === 'worktree'
    ? rawUrl(b.path, b.version)
    : `/api/git/blob?rev=${encodeURIComponent(b.rev)}&path=${encodeURIComponent(b.path)}`;

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}
