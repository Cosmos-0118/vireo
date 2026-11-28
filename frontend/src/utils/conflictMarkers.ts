/**
 * Parses git conflict markers (merge, diff3 and zdiff3 styles, any marker size) into text and
 * conflict segments, and rebuilds the file from per-block resolutions. Line endings are kept
 * exactly, so an untouched block serializes back byte-for-byte.
 */

export interface ConflictBlock {
  /** 0-based index in file order. */
  index: number;
  current: string;
  /** Common ancestor text; only present with diff3/zdiff3 markers. */
  base: string | null;
  incoming: string;
  currentLabel: string;
  baseLabel: string;
  incomingLabel: string;
  /** The block exactly as it appears in the file, markers included. */
  raw: string;
  /** 1-based line of the `<<<<<<<` marker in the working file. */
  line: number;
}

export type Segment =
  | { kind: 'text'; text: string; line: number }
  | { kind: 'conflict'; block: ConflictBlock };

export type ResolutionKind = 'current' | 'incoming' | 'both' | 'both-reverse' | 'base' | 'none' | 'custom';

export interface Resolution {
  kind: ResolutionKind;
  text: string;
}

/** Splits text into lines that keep their line terminator. */
export function splitLinesKeepEol(text: string): string[] {
  if (!text) return [];
  const out: string[] = [];
  let start = 0;
  for (let i = 0; i < text.length; i++) {
    if (text.charCodeAt(i) === 10) {
      out.push(text.slice(start, i + 1));
      start = i + 1;
    }
  }
  if (start < text.length) out.push(text.slice(start));
  return out;
}

const stripEol = (l: string) => l.replace(/\r?\n$/, '');

/** Marker size if `line` opens with `ch` repeated 7+ times then a space or end of line. */
function markerSize(line: string, ch: string): number {
  const s = stripEol(line);
  let n = 0;
  while (n < s.length && s[n] === ch) n++;
  if (n < 7) return 0;
  return n === s.length || s[n] === ' ' ? n : 0;
}

function isMarker(line: string, ch: string, size: number): boolean {
  const s = stripEol(line);
  if (s.length < size || s.slice(0, size) !== ch.repeat(size)) return false;
  return s.length === size || s[size] === ' ';
}

const labelOf = (line: string, size: number) => stripEol(line).slice(size).trim();

export function parseConflicts(text: string): Segment[] {
  const lines = splitLinesKeepEol(text);
  const segments: Segment[] = [];
  let textBuf = '';
  let textLine = 1;
  let index = 0;
  let i = 0;
  const flushText = () => {
    if (textBuf) segments.push({ kind: 'text', text: textBuf, line: textLine });
    textBuf = '';
  };
  while (i < lines.length) {
    const size = markerSize(lines[i], '<');
    if (!size) {
      if (!textBuf) textLine = i + 1;
      textBuf += lines[i++];
      continue;
    }
    // Scan for the rest of this block; markers must use the same size as its opener.
    let j = i + 1;
    let baseAt = -1;
    let sepAt = -1;
    let endAt = -1;
    for (; j < lines.length; j++) {
      const l = lines[j];
      if (sepAt < 0 && baseAt < 0 && isMarker(l, '|', size)) baseAt = j;
      else if (sepAt < 0 && stripEol(l) === '='.repeat(size)) sepAt = j;
      else if (sepAt >= 0 && isMarker(l, '>', size)) {
        endAt = j;
        break;
      } else if (sepAt < 0 && markerSize(l, '<') === size) break; // a new block before this one closed
    }
    if (sepAt < 0 || endAt < 0) {
      // Not a well-formed block: keep the line as plain text.
      if (!textBuf) textLine = i + 1;
      textBuf += lines[i++];
      continue;
    }
    flushText();
    const join = (a: number, b: number) => lines.slice(a, b).join('');
    const currentEnd = baseAt >= 0 ? baseAt : sepAt;
    segments.push({
      kind: 'conflict',
      block: {
        index: index++,
        current: join(i + 1, currentEnd),
        base: baseAt >= 0 ? join(baseAt + 1, sepAt) : null,
        incoming: join(sepAt + 1, endAt),
        currentLabel: labelOf(lines[i], size),
        baseLabel: baseAt >= 0 ? labelOf(lines[baseAt], size) : '',
        incomingLabel: labelOf(lines[endAt], size),
        raw: join(i, endAt + 1),
        line: i + 1,
      },
    });
    i = endAt + 1;
  }
  flushText();
  return segments;
}

/** Joins two sides so the second starts on its own line even if the first lacks a final newline. */
function concat(a: string, b: string, eol: string): string {
  if (!a) return b;
  if (!b) return a;
  return a.endsWith('\n') ? a + b : a + eol + b;
}

export function detectEol(text: string): string {
  return /\r\n/.test(text) ? '\r\n' : '\n';
}

export function resolutionText(block: ConflictBlock, kind: Exclude<ResolutionKind, 'custom'>, eol = '\n'): string {
  switch (kind) {
    case 'current':
      return block.current;
    case 'incoming':
      return block.incoming;
    case 'both':
      return concat(block.current, block.incoming, eol);
    case 'both-reverse':
      return concat(block.incoming, block.current, eol);
    case 'base':
      return block.base ?? '';
    case 'none':
      return '';
  }
}

export function buildResult(segments: Segment[], resolutions: Record<number, Resolution>): string {
  let out = '';
  for (const s of segments) {
    if (s.kind === 'text') out += s.text;
    else out += resolutions[s.block.index]?.text ?? s.block.raw;
  }
  return out;
}

const squash = (s: string) => s.replace(/\s+/g, '');

/**
 * A safe automatic resolution for "simple" conflicts, or null when a person must decide:
 * both sides identical, or (with a base) only one side actually changed.
 */
export function simpleResolution(block: ConflictBlock): Exclude<ResolutionKind, 'custom'> | null {
  if (block.current === block.incoming) return 'current';
  if (block.base !== null) {
    if (block.current === block.base) return 'incoming';
    if (block.incoming === block.base) return 'current';
  }
  return null;
}

/** True when the two sides differ only in whitespace (indentation, line endings, spacing). */
export function whitespaceOnly(block: ConflictBlock): boolean {
  return block.current !== block.incoming && squash(block.current) === squash(block.incoming);
}
