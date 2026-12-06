/**
 * Lightweight reactive bridge between the persistent Now Playing bar (eager shell) and the
 * heavy media playback runtime (`web/src/media/*`, loaded lazily only on articles with players).
 */

export type NowPlayingPhase = 'idle' | 'loading' | 'playing' | 'paused' | 'ended' | 'error';

export type NowPlayingEpisode = {
  src: string;
  title: string;
  show: string;
  artwork: string;
  page: string;
};

export type NowPlayingPlaybackState = {
  phase: NowPlayingPhase;
  position: number;
  duration?: number;
  progress: number;
  seekable: boolean;
  speed: number;
  volume: number;
  muted: boolean;
  volumeAdjustable: boolean;
};

export type NowPlayingSession = {
  episode: NowPlayingEpisode;
  state: NowPlayingPlaybackState;
  visual: boolean;
  controls: boolean;
};

export type NowPlayingDriver = {
  cardInView(src: string): boolean;
  watchOnScreen(src: string, report: (visible: boolean) => void): () => void;
  placeVisual(stage: HTMLElement): () => void;
  togglePlayback(): void;
  skipPlayback(seconds: number): void;
  seekPlayback(fraction: number): void;
  mutePlayback(): void;
  volumePlayback(value: number): void;
  cycleSpeed(): void;
  dismiss(): void;
};

const noop = () => {};

const idleDriver: NowPlayingDriver = {
  cardInView: () => false,
  watchOnScreen: () => noop,
  placeVisual: () => noop,
  togglePlayback: noop,
  skipPlayback: noop,
  seekPlayback: noop,
  mutePlayback: noop,
  volumePlayback: noop,
  cycleSpeed: noop,
  dismiss: noop,
};

let driver: NowPlayingDriver = idleDriver;

class NowPlayingBridge {
  session = $state.raw<NowPlayingSession | null>(null);
}

export const nowPlaying = new NowPlayingBridge();

export function registerNowPlayingDriver(next: NowPlayingDriver): void {
  driver = next;
}

export function publishNowPlaying(session: NowPlayingSession | null): void {
  nowPlaying.session = session;
}

export function cardInView(src: string): boolean {
  return driver.cardInView(src);
}

export function watchOnScreen(src: string, report: (visible: boolean) => void): () => void {
  return driver.watchOnScreen(src, report);
}

export function placeVisual(stage: HTMLElement): () => void {
  return driver.placeVisual(stage);
}

export function togglePlayback(): void {
  driver.togglePlayback();
}

export function skipPlayback(seconds: number): void {
  driver.skipPlayback(seconds);
}

export function seekPlayback(fraction: number): void {
  driver.seekPlayback(fraction);
}

export function mutePlayback(): void {
  driver.mutePlayback();
}

export function volumePlayback(value: number): void {
  driver.volumePlayback(value);
}

export function cycleSpeed(): void {
  driver.cycleSpeed();
}

export function dismiss(): void {
  driver.dismiss();
}

/** Tiny clock formatter shared with NowPlaying so the eager shell never imports `media/timing`. */
export function formatClock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '--:--';
  const whole = Math.floor(seconds);
  const hours = Math.floor(whole / 3600);
  const minutes = Math.floor((whole % 3600) / 60);
  const remaining = whole % 60;
  const pad = (value: number) => String(value).padStart(2, '0');
  return hours > 0 ? `${hours}:${pad(minutes)}:${pad(remaining)}` : `${minutes}:${pad(remaining)}`;
}
