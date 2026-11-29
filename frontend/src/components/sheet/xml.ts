/**
 * Minimal streaming XML tokenizer for OOXML parts. It never builds a DOM or holds a whole part in
 * memory: text arrives in chunks, complete tags are dispatched, and the unfinished tail is carried.
 * Namespace prefixes are stripped from element names (`x:c` → `c`); attributes are read on demand.
 */

export interface XmlHandler {
  open(name: string, attrs: string, selfClosing: boolean): void;
  close(name: string): void;
  /** Raw (undecoded) text between tags; may arrive in pieces. */
  text(raw: string): void;
}

const localName = (s: string) => {
  const i = s.indexOf(':');
  return i < 0 ? s : s.slice(i + 1);
};

/** Index of the `>` closing the tag that starts at `lt`, skipping `>` inside quoted attribute values. */
function tagEnd(buf: string, lt: number): number {
  let gt = buf.indexOf('>', lt);
  while (gt >= 0) {
    let q = 0;
    for (let k = buf.indexOf('"', lt); k >= 0 && k < gt; k = buf.indexOf('"', k + 1)) q++;
    if (q % 2 === 0) return gt;
    gt = buf.indexOf('>', gt + 1);
  }
  return -1;
}

export async function scanXml(stream: ReadableStream<string>, h: XmlHandler, stop?: () => boolean): Promise<void> {
  const reader = stream.getReader();
  let buf = '';
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buf = buf ? buf + value : value;
    let i = 0;
    for (;;) {
      const lt = buf.indexOf('<', i);
      if (lt < 0) {
        if (i < buf.length) h.text(buf.slice(i));
        i = buf.length;
        break;
      }
      if (lt > i) h.text(buf.slice(i, lt));
      i = lt;
      const c = buf.charCodeAt(lt + 1);
      if (c === 33 /* ! */) {
        // Comment / CDATA / doctype: find its real terminator.
        const term = buf.startsWith('<!--', lt) ? '-->' : buf.startsWith('<![CDATA[', lt) ? ']]>' : '>';
        const end = buf.indexOf(term, lt + 2);
        if (end < 0) break;
        if (term === ']]>') h.text(escapeText(buf.slice(lt + 9, end)));
        i = end + term.length;
        continue;
      }
      const gt = tagEnd(buf, lt);
      if (gt < 0) break; // tag continues in the next chunk
      i = gt + 1;
      if (c === 63 /* ? */) continue;
      if (c === 47 /* / */) {
        h.close(localName(buf.slice(lt + 2, gt).trim()));
        continue;
      }
      let body = buf.slice(lt + 1, gt);
      const self = body.endsWith('/');
      if (self) body = body.slice(0, -1);
      let sp = 0;
      while (sp < body.length && body.charCodeAt(sp) > 32) sp++;
      const name = localName(body.slice(0, sp));
      h.open(name, body.slice(sp), self);
      if (self) h.close(name);
    }
    buf = i < buf.length ? buf.slice(i) : '';
    if (stop?.()) {
      await reader.cancel().catch(() => {});
      return;
    }
  }
}

const attrRes = new Map<string, RegExp>();

/** Attribute value (decoded) by exact name, e.g. `r`, `t`, `r:id`. */
export function attr(attrs: string, name: string): string | null {
  let re = attrRes.get(name);
  if (!re) {
    re = new RegExp(`(?:^|\\s)${name.replace(/[\\.:]/g, '\\$&')}\\s*=\\s*(?:"([^"]*)"|'([^']*)')`);
    attrRes.set(name, re);
  }
  const m = re.exec(attrs);
  if (!m) return null;
  const v = m[1] ?? m[2];
  return v.includes('&') ? decode(v) : v;
}

const ENT: Record<string, string> = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'" };

export function decode(s: string): string {
  if (!s.includes('&')) return s;
  return s.replace(/&(#x[0-9a-f]+|#\d+|amp|lt|gt|quot|apos);/gi, (m, e: string) => {
    if (e[0] !== '#') return ENT[e.toLowerCase()] ?? m;
    const cp = e[1] === 'x' || e[1] === 'X' ? parseInt(e.slice(2), 16) : parseInt(e.slice(1), 10);
    return Number.isFinite(cp) && cp <= 0x10ffff ? String.fromCodePoint(cp) : m;
  });
}

/** CDATA content is literal; re-escape `&` so the handler's later `decode` leaves it intact. */
const escapeText = (s: string) => s.replace(/&/g, '&amp;');

/** Excel's `_xHHHH_` escapes (control characters in strings). */
export const unescapeOoxml = (s: string) =>
  s.includes('_x') ? s.replace(/_x([0-9A-Fa-f]{4})_/g, (_, h: string) => String.fromCharCode(parseInt(h, 16))) : s;

/** Column index (0-based) from a cell reference like `AB12`. */
export function colOf(ref: string): number {
  let c = 0;
  for (let i = 0; i < ref.length; i++) {
    const ch = ref.charCodeAt(i) | 32; // lowercase
    if (ch < 97 || ch > 122) break;
    c = c * 26 + (ch - 96);
  }
  return c - 1;
}

/** Row index (0-based) from a cell reference like `AB12`. */
export function rowOf(ref: string): number {
  let i = 0;
  while (i < ref.length && ref.charCodeAt(i) > 57) i++;
  return parseInt(ref.slice(i), 10) - 1;
}

/** `A1:C5` → `[r1, c1, r2, c2]` (0-based, inclusive). */
export function rangeOf(ref: string): [number, number, number, number] | null {
  const [a, b = a] = ref.split(':');
  const r1 = rowOf(a);
  const c1 = colOf(a);
  const r2 = rowOf(b);
  const c2 = colOf(b);
  return [r1, c1, r2, c2].every((n) => Number.isFinite(n) && n >= 0) ? [r1, c1, r2, c2] : null;
}
