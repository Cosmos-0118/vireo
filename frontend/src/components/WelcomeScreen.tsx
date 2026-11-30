import React, { useEffect, useRef } from 'react';

// Chunky pixel "V" (# = filled).
const V_SHAPE = [
  '##.......##',
  '.##.....##.',
  '.##.....##.',
  '..##...##..',
  '..##...##..',
  '...##.##...',
  '....###....',
  '.....#.....',
];

const COLS = 15;
const ROWS = 14;
const OFFSET_X = 2;
const OFFSET_Y = 5;
const CELL = 12;
const GAP = 2;

// Everything is phase-locked to one period so the loop is seamless: the
// shimmer completes SHIMMER_CYCLES whole waves and every sparkle completes a
// whole number of falls per LOOP_SECONDS.
const LOOP_SECONDS = 6;
const SHIMMER_CYCLES = 2;
const TAU = Math.PI * 2;

// x = column, phase = start offset within the loop (0..1), cycles = falls per loop.
const SPARKLES = [
  { x: 1, phase: 0.0, cycles: 1 },
  { x: 3, phase: 0.62, cycles: 1 },
  { x: 5, phase: 0.28, cycles: 1 },
  { x: 7, phase: 0.81, cycles: 1 },
  { x: 9, phase: 0.45, cycles: 1 },
  { x: 11, phase: 0.12, cycles: 1 },
  { x: 13, phase: 0.7, cycles: 1 },
];

function PixelV() {
  const ref = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = ref.current;
    const ctx = canvas?.getContext('2d');
    if (!canvas || !ctx) return;

    const width = COLS * CELL;
    const height = ROWS * CELL;
    const dpr = window.devicePixelRatio || 1;
    canvas.width = width * dpr;
    canvas.height = height * dpr;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    const readColor = () =>
      getComputedStyle(canvas).getPropertyValue('--accent').trim() || '#3b82f6';
    let color = readColor();
    const reduced = window.matchMedia('(prefers-reduced-motion: reduce)').matches;

    const size = CELL - GAP;
    const px = (x: number, y: number, alpha: number) => {
      if (alpha <= 0) return;
      ctx.globalAlpha = alpha;
      // Snap to device pixels so gliding squares stay crisp.
      const sx = Math.round(x * CELL * dpr) / dpr;
      const sy = Math.round(y * CELL * dpr) / dpr;
      ctx.fillRect(sx, sy, size, size);
    };

    // phase: 0..1 position within the loop.
    const draw = (phase: number) => {
      ctx.clearRect(0, 0, width, height);
      ctx.fillStyle = color;

      V_SHAPE.forEach((row, ry) => {
        for (let rx = 0; rx < row.length; rx++) {
          if (row[rx] !== '#') continue;
          // Diagonal shimmer sweeping across the V.
          const wave = Math.sin((rx + ry) * 0.7 - phase * TAU * SHIMMER_CYCLES);
          const alpha = reduced ? 0.9 : 0.55 + 0.45 * ((wave + 1) / 2);
          px(rx + OFFSET_X, ry + OFFSET_Y, alpha);
        }
      });

      if (!reduced) {
        // Sparkles glide from just above the canvas down toward the V, fading
        // in and out so the wrap-around is invisible.
        const top = -1;
        const span = OFFSET_Y - 1 - top;
        for (const s of SPARKLES) {
          const u = (((phase * s.cycles + s.phase) % 1) + 1) % 1;
          const envelope = Math.sin(Math.PI * u);
          px(s.x, top + u * span, 0.6 * envelope * envelope);
        }
      }
      ctx.globalAlpha = 1;
    };

    // Themes are applied as inline CSS vars on <html>; pick up accent changes live.
    const root = document.documentElement;
    const observer = new MutationObserver(() => {
      const next = readColor();
      if (next === color) return;
      color = next;
      if (reduced) draw(0);
    });
    observer.observe(root, { attributes: true, attributeFilter: ['style', 'class', 'data-theme-type'] });

    if (reduced) {
      draw(0);
      return () => observer.disconnect();
    }

    let raf = 0;
    const start = performance.now();
    const loop = (now: number) => {
      draw((((now - start) / 1000) % LOOP_SECONDS) / LOOP_SECONDS);
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => {
      cancelAnimationFrame(raf);
      observer.disconnect();
    };
  }, []);

  return (
    <canvas
      ref={ref}
      style={{ width: COLS * CELL, height: ROWS * CELL }}
      aria-hidden="true"
      className="select-none"
    />
  );
}

interface WelcomeAction {
  label: string;
  onClick: () => void;
  primary?: boolean;
}

export const WelcomeScreen: React.FC<{ actions: WelcomeAction[] }> = ({ actions }) => (
  <div className="flex-1 min-h-0 overflow-y-auto flex flex-col items-center justify-center-safe p-8 gap-6">
    <PixelV />
    <h2 className="text-xl font-semibold tracking-tight text-[var(--text-primary)]">Vireo</h2>
    <div className="flex flex-wrap items-center justify-center gap-2 text-[13px]">
      {actions.map((a) => (
        <button
          key={a.label}
          onClick={a.onClick}
          className={
            a.primary
              ? 'px-3.5 py-1.5 rounded-md bg-[var(--accent)] text-[var(--accent-fg)] font-medium cursor-pointer hover:opacity-90 transition-opacity'
              : 'px-3.5 py-1.5 rounded-md text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer transition-colors'
          }
        >
          {a.label}
        </button>
      ))}
    </div>
  </div>
);
