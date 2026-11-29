/** Reads ZIP-family archives over HTTP Range: the central directory (end of file) and single entries. */
import { formatBytes } from './media';

export interface ZipEntry {
  name: string;
  size: number;
  csize: number;
  method: number;
  dir: boolean;
  /** Absolute offset of the entry's local header. */
  offset: number;
}

const MAX_CD = 64 * 1024 * 1024;
const MAX_ENTRIES = 200_000;
export const ZIP_METHODS: Record<number, string> = { 0: 'Stored', 8: 'Deflate', 9: 'Deflate64', 12: 'BZip2', 14: 'LZMA', 93: 'Zstd', 95: 'XZ', 99: 'AES' };

/**
 * Archives are only ever fetched from this app's own origin (the raw-file endpoint). Anything else —
 * another host, a non-http(s) scheme — is rejected, and the request is rebuilt on the trusted origin.
 */
function sameOriginUrl(url: string): string {
  const u = new URL(url, location.href);
  if ((u.protocol !== 'http:' && u.protocol !== 'https:') || u.origin !== location.origin) {
    throw new Error('Refusing to fetch an archive from another origin');
  }
  return location.origin + u.pathname + u.search;
}

async function readRange(url: string, start: number, end: number, signal: AbortSignal): Promise<DataView> {
  const r = await fetch(sameOriginUrl(url), { headers: { Range: `bytes=${start}-${end}` }, signal });
  if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
  return new DataView(await r.arrayBuffer());
}

export async function listZip(url: string, size: number, signal: AbortSignal) {
  const tailLen = Math.min(size, 22 + 0xffff);
  const tailStart = size - tailLen;
  const tail = await readRange(url, tailStart, size - 1, signal);
  let eo = -1;
  for (let i = tail.byteLength - 22; i >= 0; i--) {
    if (tail.getUint32(i, true) === 0x06054b50) {
      eo = i;
      break;
    }
  }
  if (eo < 0) throw new Error('Not a ZIP archive (no central directory found)');
  let count = tail.getUint16(eo + 10, true);
  let cdSize = tail.getUint32(eo + 12, true);
  let cdOff = tail.getUint32(eo + 16, true);
  let recordAt = tailStart + eo; // where the directory should end
  if (count === 0xffff || cdSize === 0xffffffff || cdOff === 0xffffffff) {
    const loc = eo - 20;
    if (loc >= 0 && tail.getUint32(loc, true) === 0x07064b50) {
      const z64 = Number(tail.getBigUint64(loc + 8, true));
      const z = await readRange(url, z64, z64 + 55, signal);
      if (z.getUint32(0, true) !== 0x06064b50) throw new Error('Corrupt ZIP64 directory record');
      count = Number(z.getBigUint64(32, true));
      cdSize = Number(z.getBigUint64(40, true));
      cdOff = Number(z.getBigUint64(48, true));
      recordAt = z64;
    }
  }
  if (cdSize > MAX_CD) throw new Error(`Central directory too large (${formatBytes(cdSize)})`);
  if (!cdSize) return { entries: [] as ZipEntry[], count, truncated: false };
  // Self-extracting / prefixed archives store offsets relative to the ZIP data, not the file.
  const stated = cdOff;
  if (cdOff + cdSize > size) cdOff = recordAt - cdSize;
  let cd = await readRange(url, cdOff, cdOff + cdSize - 1, signal);
  if (cd.getUint32(0, true) !== 0x02014b50 && recordAt - cdSize !== cdOff) {
    cdOff = recordAt - cdSize;
    cd = await readRange(url, cdOff, recordAt - 1, signal);
  }
  // Local header offsets share the same prefix shift as the directory.
  const shift = cdOff - stated;
  const dec = new TextDecoder();
  const entries: ZipEntry[] = [];
  let p = 0;
  while (p + 46 <= cd.byteLength && cd.getUint32(p, true) === 0x02014b50 && entries.length < MAX_ENTRIES) {
    const method = cd.getUint16(p + 10, true);
    let csize = cd.getUint32(p + 20, true);
    let usize = cd.getUint32(p + 24, true);
    const n = cd.getUint16(p + 28, true);
    const x = cd.getUint16(p + 30, true);
    const c = cd.getUint16(p + 32, true);
    const name = dec.decode(new Uint8Array(cd.buffer, cd.byteOffset + p + 46, Math.min(n, cd.byteLength - p - 46)));
    let offset = cd.getUint32(p + 42, true);
    if (usize === 0xffffffff || csize === 0xffffffff || offset === 0xffffffff) {
      // ZIP64 extended info (id 1): uncompressed size, compressed size, offset, each only when saturated.
      for (let q = p + 46 + n, end = Math.min(q + x, cd.byteLength); q + 4 <= end; ) {
        const id = cd.getUint16(q, true);
        const len = cd.getUint16(q + 2, true);
        if (id === 1) {
          let r = q + 4;
          const take = () => {
            const v = r + 8 <= end ? Number(cd.getBigUint64(r, true)) : 0;
            r += 8;
            return v;
          };
          if (usize === 0xffffffff) usize = take();
          if (csize === 0xffffffff) csize = take();
          if (offset === 0xffffffff) offset = take();
          break;
        }
        q += 4 + len;
      }
    }
    entries.push({ name, size: usize, csize, method, dir: name.endsWith('/'), offset: offset + shift });
    p += 46 + n + x + c;
  }
  entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  return { entries, count, truncated: entries.length < count };
}


/** Decompressed bytes of one entry, streamed (Stored or Deflate via the native `DecompressionStream`). */
export async function openEntry(url: string, e: ZipEntry, signal: AbortSignal): Promise<ReadableStream<Uint8Array>> {
  const h = await readRange(url, e.offset, e.offset + 29, signal);
  if (h.getUint32(0, true) !== 0x04034b50) throw new Error(`Corrupt archive entry: ${e.name}`);
  if (!e.csize) return new Blob([]).stream();
  const start = e.offset + 30 + h.getUint16(26, true) + h.getUint16(28, true);
  const r = await fetch(sameOriginUrl(url), { headers: { Range: `bytes=${start}-${start + e.csize - 1}` }, signal });
  if (!r.ok || !r.body) throw new Error(`HTTP ${r.status} reading ${e.name}`);
  if (e.method === 0) return r.body;
  if (e.method === 8) return r.body.pipeThrough(new DecompressionStream('deflate-raw'));
  throw new Error(`Unsupported compression (${ZIP_METHODS[e.method] ?? e.method}) in ${e.name}`);
}
