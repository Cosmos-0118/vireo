/** Lists a ZIP-family archive by reading only its central directory (end of file) via HTTP Range. */
import { formatBytes } from './media';

export interface ZipEntry {
  name: string;
  size: number;
  csize: number;
  method: number;
  dir: boolean;
}

const MAX_CD = 64 * 1024 * 1024;
const MAX_ENTRIES = 200_000;
export const ZIP_METHODS: Record<number, string> = { 0: 'Stored', 8: 'Deflate', 9: 'Deflate64', 12: 'BZip2', 14: 'LZMA', 93: 'Zstd', 95: 'XZ', 99: 'AES' };

async function readRange(url: string, start: number, end: number, signal: AbortSignal): Promise<DataView> {
  const r = await fetch(url, { headers: { Range: `bytes=${start}-${end}` }, signal });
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
  if (cdOff + cdSize > size) cdOff = recordAt - cdSize;
  let cd = await readRange(url, cdOff, cdOff + cdSize - 1, signal);
  if (cd.getUint32(0, true) !== 0x02014b50 && recordAt - cdSize !== cdOff) {
    cd = await readRange(url, recordAt - cdSize, recordAt - 1, signal);
  }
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
    if (usize === 0xffffffff || csize === 0xffffffff) {
      // ZIP64 extended info (id 1): uncompressed then compressed size, each only when saturated.
      for (let q = p + 46 + n, end = Math.min(q + x, cd.byteLength); q + 4 <= end; ) {
        const id = cd.getUint16(q, true);
        const len = cd.getUint16(q + 2, true);
        if (id === 1) {
          let r = q + 4;
          if (usize === 0xffffffff && r + 8 <= end) {
            usize = Number(cd.getBigUint64(r, true));
            r += 8;
          }
          if (csize === 0xffffffff && r + 8 <= end) csize = Number(cd.getBigUint64(r, true));
          break;
        }
        q += 4 + len;
      }
    }
    entries.push({ name, size: usize, csize, method, dir: name.endsWith('/') });
    p += 46 + n + x + c;
  }
  entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  return { entries, count, truncated: entries.length < count };
}

