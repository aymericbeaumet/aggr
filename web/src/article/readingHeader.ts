/**
 * Reading progress and the folding header are scroll-driven animations in the stylesheet. Where
 * the browser has no scroll timelines, the bar and the fold follow the scroll from here: the bar
 * on its own transform, the fold through the same `--header-progress` the timeline would set, so
 * both browsers get the same header. Where `calc-size()` is missing (Safari), the title's natural
 * height is measured once per resize so its container scales cleanly alongside the transformed
 * heading. The measurements go on the header's inline style, which no component binds.
 */
export function installReadingHeader(signal: AbortSignal): void {
  const header = document.querySelector("body[data-kind='item'] .itemhead");
  if (!(header instanceof HTMLElement)) return;
  measureFold(header, signal);
  if (!CSS.supports('animation-timeline: scroll()')) driveFold(header, signal);
}

/** The scroll distance over which the header folds: the stylesheet's `animation-range: 0 12rem`. */
export const FOLD_RANGE_REM = 12;

/** The fold as a share of its range, for a scroll position. */
export function foldProgress(scrollY: number, remPx: number): number {
  const range = FOLD_RANGE_REM * remPx;
  return range > 0 ? Math.min(1, Math.max(0, scrollY / range)) : 0;
}

function driveFold(header: HTMLElement, signal: AbortSignal): void {
  const bar = header.querySelector('.itemhead-progress');
  const readRem = () => parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
  let rem = readRem();
  let lastBar = -1;
  let lastFold = -1;
  let frame = 0;
  const paint = () => {
    frame = 0;
    const scrollY = window.scrollY;
    const range = document.documentElement.scrollHeight - window.innerHeight;
    const progress = range > 0 ? Math.min(1, Math.max(0, scrollY / range)) : 0;
    const fold = foldProgress(scrollY, rem);
    if (bar instanceof HTMLElement && progress !== lastBar) {
      lastBar = progress;
      bar.style.transform = `scaleX(${progress})`;
    }
    if (fold !== lastFold) {
      lastFold = fold;
      header.style.setProperty('--header-progress', String(fold));
    }
  };
  const schedule = () => {
    if (!frame) frame = requestAnimationFrame(paint);
  };
  const resized = () => {
    rem = readRem();
    schedule();
  };
  window.addEventListener('scroll', schedule, { passive: true, signal });
  window.addEventListener('resize', resized, { passive: true, signal });
  signal.addEventListener('abort', () => {
    if (frame) cancelAnimationFrame(frame);
    header.style.removeProperty('--header-progress');
  });
  paint();
}

function measureFold(header: HTMLElement, signal: AbortSignal): void {
  if (!('ResizeObserver' in window) || CSS.supports('height: calc-size(auto, size)')) return;
  const title = header.querySelector('.itemhead-title');
  if (!title) return;
  // The untransformed border box: the title is scaled, and whole pixels would jolt the fold.
  const observer = new ResizeObserver((entries) => {
    for (const entry of entries) {
      const height = entry.borderBoxSize?.[0]?.blockSize ?? entry.contentRect.height;
      header.style.setProperty('--title-height', `${height}px`);
    }
  });
  observer.observe(title);
  signal.addEventListener('abort', () => observer.disconnect());
}
