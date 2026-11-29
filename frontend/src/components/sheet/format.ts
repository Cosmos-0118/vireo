/**
 * Excel number-format rendering (the common subset): General, fixed decimals, thousands, scaling
 * commas, percent, scientific, currency/literal affixes, multi-section (pos;neg;zero;text), dates,
 * times and elapsed time, 1900 and 1904 date systems. Each format code compiles once into a closure.
 */

export type NumFormatter = (v: number, style: number) => string;

const MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];
const DAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];

export function general(v: number): string {
  if (!Number.isFinite(v)) return '#NUM!';
  if (Number.isInteger(v) && Math.abs(v) < 1e11) return String(v);
  const a = Math.abs(v);
  if (a !== 0 && (a >= 1e11 || a < 1e-6)) {
    const [m, e] = v.toExponential(5).split('e');
    const ev = Number(e);
    return `${m.replace(/\.?0+$/, '')}E${ev < 0 ? '-' : '+'}${String(Math.abs(ev)).padStart(2, '0')}`;
  }
  return String(Number(v.toPrecision(11)));
}

/** Split on `;` outside quotes, brackets and escapes. */
function sections(code: string): string[] {
  const out: string[] = [];
  let cur = '';
  let q = false;
  let br = false;
  for (let i = 0; i < code.length; i++) {
    const ch = code[i];
    if (ch === '\\' && !q) {
      cur += ch + (code[i + 1] ?? '');
      i++;
      continue;
    }
    if (ch === '"') q = !q;
    else if (!q && ch === '[') br = true;
    else if (!q && ch === ']') br = false;
    else if (ch === ';' && !q && !br) {
      out.push(cur);
      cur = '';
      continue;
    }
    cur += ch;
  }
  out.push(cur);
  return out;
}

/** Remove quoted literals, escapes, fills and `[...]` (except elapsed `[h]`/`[mm]`/`[ss]`) so token checks see only format characters. */
const bare = (s: string) =>
  s.replace(/"[^"]*"/g, '').replace(/\\./g, '').replace(/\[(?![hms]+\])[^\]]*\]/gi, '').replace(/[_*]./g, '');

const isDateSection = (s: string) => /[ymdhs]/i.test(bare(s).replace(/general/gi, '').replace(/E[+-]/g, ''));

function serialParts(v: number, date1904: boolean) {
  let days = Math.floor(v);
  let secs = Math.round((v - days) * 86400 * 1000) / 1000;
  if (secs >= 86400) {
    days += 1;
    secs -= 86400;
  }
  if (!date1904 && days < 61) days += days === 60 ? 0 : 1; // Lotus 1-2-3 leap-year bug
  const epoch = date1904 ? Date.UTC(1904, 0, 1) : Date.UTC(1899, 11, 30);
  const d = new Date(epoch + days * 86400000);
  return { d, secs };
}

type Tok = { k: string; s?: string };

function tokenizeDate(sec: string): Tok[] {
  const toks: Tok[] = [];
  let i = 0;
  const lower = sec.toLowerCase();
  while (i < sec.length) {
    const ch = sec[i];
    const lc = lower[i];
    if (ch === '"') {
      const j = sec.indexOf('"', i + 1);
      toks.push({ k: 'lit', s: sec.slice(i + 1, j < 0 ? sec.length : j) });
      i = j < 0 ? sec.length : j + 1;
    } else if (ch === '\\') {
      toks.push({ k: 'lit', s: sec[i + 1] ?? '' });
      i += 2;
    } else if (ch === '_' || ch === '*') {
      if (ch === '_') toks.push({ k: 'lit', s: ' ' });
      i += 2;
    } else if (ch === '[') {
      const j = sec.indexOf(']', i);
      const inner = sec.slice(i + 1, j < 0 ? sec.length : j).toLowerCase();
      if (/^h+$/.test(inner)) toks.push({ k: '[h]' });
      else if (/^m+$/.test(inner)) toks.push({ k: '[m]' });
      else if (/^s+$/.test(inner)) toks.push({ k: '[s]' });
      i = j < 0 ? sec.length : j + 1;
    } else if (lower.startsWith('am/pm', i)) {
      toks.push({ k: 'ampm' });
      i += 5;
    } else if (lower.startsWith('a/p', i)) {
      toks.push({ k: 'ap' });
      i += 3;
    } else if ('ymdhs'.includes(lc)) {
      let j = i;
      while (lower[j] === lc) j++;
      toks.push({ k: lc.repeat(Math.min(j - i, lc === 'y' ? 4 : lc === 'm' || lc === 'd' ? 5 : 2)) });
      i = j;
    } else if (ch === '.' && /0/.test(sec[i + 1] ?? '')) {
      let j = i + 1;
      while (sec[j] === '0') j++;
      toks.push({ k: 'frac', s: String(j - i - 1) });
      i = j;
    } else {
      toks.push({ k: 'lit', s: ch });
      i++;
    }
  }
  // `m` after h or before s means minutes.
  const timeIdx = toks.map((t, n) => (t.k[0] === 'h' || t.k[0] === 's' || t.k === '[h]' ? n : -1)).filter((n) => n >= 0);
  toks.forEach((t, n) => {
    if (t.k[0] !== 'm' || t.k.length > 2) return;
    const prev = [...timeIdx].reverse().find((x) => x < n);
    const next = timeIdx.find((x) => x > n);
    const pk = prev != null ? toks[prev].k : '';
    const nk = next != null ? toks[next].k : '';
    const between = (a: number, b: number) => toks.slice(a + 1, b).every((x) => x.k === 'lit');
    if ((pk[0] === 'h' || pk === '[h]') && prev != null && between(prev, n)) t.k = t.k === 'm' ? 'M' : 'MM';
    else if (nk[0] === 's' && next != null && between(n, next)) t.k = t.k === 'm' ? 'M' : 'MM';
  });
  return toks;
}

function compileDate(sec: string, date1904: boolean) {
  const toks = tokenizeDate(sec);
  const hasAmPm = toks.some((t) => t.k === 'ampm' || t.k === 'ap');
  const p2 = (n: number) => String(n).padStart(2, '0');
  return (v: number) => {
    if (v < 0) return '#'.repeat(8);
    const { d, secs } = serialParts(v, date1904);
    const fracTok = toks.find((t) => t.k === 'frac');
    const whole = fracTok ? Math.floor(secs) : Math.round(secs);
    const H = Math.floor(whole / 3600) % 24;
    const M = Math.floor(whole / 60) % 60;
    const S = whole % 60;
    const h12 = H % 12 || 12;
    let out = '';
    for (const t of toks) {
      switch (t.k) {
        case 'lit': out += t.s; break;
        case 'yyyy': case 'yyy': out += d.getUTCFullYear(); break;
        case 'yy': case 'y': out += p2(d.getUTCFullYear() % 100); break;
        case 'mmmmm': out += MONTHS[d.getUTCMonth()][0]; break;
        case 'mmmm': out += MONTHS[d.getUTCMonth()]; break;
        case 'mmm': out += MONTHS[d.getUTCMonth()].slice(0, 3); break;
        case 'mm': out += p2(d.getUTCMonth() + 1); break;
        case 'm': out += d.getUTCMonth() + 1; break;
        case 'ddddd': case 'dddd': out += DAYS[d.getUTCDay()]; break;
        case 'ddd': out += DAYS[d.getUTCDay()].slice(0, 3); break;
        case 'dd': out += p2(d.getUTCDate()); break;
        case 'd': out += d.getUTCDate(); break;
        case 'hh': out += p2(hasAmPm ? h12 : H); break;
        case 'h': out += hasAmPm ? h12 : H; break;
        case 'MM': out += p2(M); break;
        case 'M': out += M; break;
        case 'ss': out += p2(S); break;
        case 's': out += S; break;
        case 'frac': out += '.' + (secs % 1).toFixed(Number(t.s)).slice(2); break;
        case '[h]': out += Math.floor(v * 24); break;
        case '[m]': out += Math.floor(v * 1440); break;
        case '[s]': out += Math.floor(v * 86400); break;
        case 'ampm': out += H < 12 ? 'AM' : 'PM'; break;
        case 'ap': out += H < 12 ? 'A' : 'P'; break;
      }
    }
    return out;
  };
}

/** Literal text of a number section, with format characters as `\0` placeholders squeezed to one run. */
function affixes(sec: string): { pre: string; suf: string; core: string } {
  let lit = '';
  let core = '';
  let pre = '';
  let seenCore = false;
  const flushLit = () => {
    if (!seenCore) pre += lit;
    lit = '';
  };
  for (let i = 0; i < sec.length; i++) {
    const ch = sec[i];
    if (ch === '"') {
      const j = sec.indexOf('"', i + 1);
      lit += sec.slice(i + 1, j < 0 ? sec.length : j);
      i = j < 0 ? sec.length : j;
    } else if (ch === '\\') {
      lit += sec[++i] ?? '';
    } else if (ch === '_') {
      lit += ' ';
      i++;
    } else if (ch === '*') {
      i++;
    } else if (ch === '[') {
      const j = sec.indexOf(']', i);
      const inner = sec.slice(i + 1, j < 0 ? sec.length : j);
      const cur = /^\$([^-]*)/.exec(inner); // [$€-407] → €
      if (cur) lit += cur[1];
      i = j < 0 ? sec.length : j;
    } else if ('0#?.,'.includes(ch) || (ch === 'E' && /[+-]/.test(sec[i + 1] ?? '')) || ((ch === '+' || ch === '-') && sec[i - 1] === 'E')) {
      flushLit();
      seenCore = true;
      core += ch;
    } else if (ch === '%') {
      lit += '%';
      core += '%';
    } else {
      lit += ch;
    }
  }
  return { pre, suf: lit, core };
}

const nfCache = new Map<string, Intl.NumberFormat>();
const nf = (min: number, dec: number, group: boolean) => {
  const key = `${min}|${dec}|${group}`;
  let f = nfCache.get(key);
  if (!f) {
    f = new Intl.NumberFormat('en-US', {
      minimumIntegerDigits: Math.max(1, min),
      minimumFractionDigits: dec,
      maximumFractionDigits: dec,
      useGrouping: group,
    });
    nfCache.set(key, f);
  }
  return f;
};

function compileNumber(sec: string): (v: number) => string {
  const { pre, suf, core } = affixes(sec);
  if (!/[0#?]/.test(core)) return () => pre + suf; // literal-only section
  const pct = (core.match(/%/g) ?? []).length;
  const digits = core.replace(/%/g, '');
  const sci = /E[+-]/i.exec(digits);
  const rawMant = sci ? digits.slice(0, sci.index) : digits;
  const scale = /,+$/.exec(rawMant)?.[0].length ?? 0; // `0,` thousands, `0.0,,` millions
  const mant = scale ? rawMant.slice(0, -scale) : rawMant;
  const dot = mant.indexOf('.');
  const intPart = dot < 0 ? mant : mant.slice(0, dot);
  const decPart = dot < 0 ? '' : mant.slice(dot + 1);
  const dec = (decPart.match(/[0#?]/g) ?? []).length;
  const minDec = (decPart.match(/[0?]/g) ?? []).length;
  const group = /[0#?],[0#?]/.test(intPart);
  const minInt = (intPart.match(/0/g) ?? []).length;
  return (v: number) => {
    let x = v * 100 ** pct / 1000 ** scale;
    if (sci) {
      const expDigits = (digits.slice(sci.index + 2).match(/0/g) ?? []).length;
      const [m, e] = Math.abs(x).toExponential(dec).split('e');
      const ev = Number(e);
      return pre + m + 'E' + (ev < 0 ? '-' : '+') + String(Math.abs(ev)).padStart(expDigits, '0') + suf;
    }
    x = Math.abs(x);
    let s = nf(minInt, dec, group).format(x);
    if (minDec < dec && s.includes('.')) {
      // `#` decimals are optional: trim trailing zeros down to the required count.
      const [i, f] = s.split('.');
      const trimmed = f.replace(/0+$/, '').padEnd(minDec, '0');
      s = trimmed ? `${i}.${trimmed}` : minInt === 0 && i === '0' ? '0' : i;
    }
    if (minInt === 0 && s.startsWith('0.')) s = s.slice(1);
    return pre + s + suf;
  };
}

export function compileFormat(code: string, date1904: boolean): (v: number) => string {
  if (!code || /^general$/i.test(code.trim()) || code === '@') return general;
  const secs = sections(code);
  const fns = secs.slice(0, 3).map((s) => {
    const clean = s.replace(/\[(?:Red|Black|Blue|Cyan|Green|Magenta|White|Yellow|Color\s*\d+)\]/gi, '').replace(/\[[<>=][^\]]*\]/g, '');
    if (/^\s*general\s*$/i.test(clean)) return general;
    return isDateSection(clean) ? compileDate(clean, date1904) : compileNumber(clean);
  });
  const [pos, neg, zero] = fns;
  return (v: number) => {
    if (v > 0 || fns.length === 1) {
      const s = pos(v);
      // A single section shows its own minus sign (dates excluded).
      return v < 0 && fns.length === 1 && !isDateSection(secs[0]) ? '-' + s : s;
    }
    if (v < 0) return neg ? neg(-v) : '-' + pos(-v);
    return (zero ?? pos)(v);
  };
}

/** Formatter keyed by cell style (index into `cellXfs`), compiled lazily and cached per code. */
export function makeFormatter(xfFormats: string[], date1904: boolean): NumFormatter {
  const byCode = new Map<string, (v: number) => string>();
  const byStyle: ((v: number) => string)[] = [];
  return (v, style) => {
    let fn: ((v: number) => string) | undefined = byStyle[style];
    if (!fn) {
      const code = xfFormats[style] ?? 'General';
      fn = byCode.get(code);
      if (!fn) {
        try {
          fn = compileFormat(code, date1904);
        } catch {
          fn = general;
        }
        byCode.set(code, fn);
      }
      byStyle[style] = fn;
    }
    return fn(v);
  };
}

/** Text-format (`@`) and date formats render left/right like Excel; numbers right, text left. */
export const isTextFormat = (code: string | undefined) => code === '@';
