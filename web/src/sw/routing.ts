// Fetch strategies: pages fresh when the network answers, content-addressed assets from cache
// first, and everything else current with the cache as a last resort.

import { ASSET_LIMIT, PAGE_LIMIT, trim } from './caches';
import type { WorkerContext } from './context';
import { protectedResponse } from './protected';
import type { ExtendableEventLike, FetchEventLike } from './types';

export type Route = 'page' | 'asset' | 'mutable';

export type RequestLike = Pick<Request, 'method' | 'url' | 'mode' | 'headers'>;

const MAX_RUNTIME_ASSET_BYTES = 4 * 1024 * 1024;

/** Which strategy answers a request, or `null` for one the worker leaves to the browser. */
export function classify(request: RequestLike, origin: string, scopePath: string): Route | null {
  if (request.method !== 'GET') return null;
  const url = new URL(request.url);
  if (url.origin !== origin || !url.pathname.startsWith(scopePath)) return null;
  const accept = request.headers.get('accept') || '';
  if (accept.includes('text/event-stream') || url.pathname.startsWith(`${scopePath}__aggr/`)) return null;
  if (request.mode === 'navigate' || accept.includes('text/html')) return 'page';
  if (immutable(scopePath, url.pathname)) return 'asset';
  // Everything else (feeds, manifests, item representations) should stay current.
  return 'mutable';
}

function cacheable(response: Response): boolean {
  if (response.status !== 200) return false;
  if ((response.headers.get('content-type') || '').includes('text/event-stream')) return false;
  const control = (response.headers.get('cache-control') || '').toLowerCase();
  return !control.split(',').some((directive) => directive.trim() === 'no-store');
}

/** Content-addressed URLs never change meaning, so they are safe to serve from cache first. */
export function immutable(scopePath: string, pathname: string): boolean {
  const rest = pathname.slice(scopePath.length);
  if (/^pagefind\/[0-9a-f]{64}\//.test(rest)) return true;
  if (!rest.startsWith('assets/')) return false;
  const name = rest.split('/').pop() || '';
  const stem = name.includes('.') ? name.slice(0, name.lastIndexOf('.')) : name;
  if (/^(images|previews|documents)\//.test(rest.slice('assets/'.length)) && /^[0-9a-f]{40}$/.test(stem)) return true;
  if (rest.startsWith('assets/app/') && /\.(js|css)$/.test(name) && /-[A-Za-z0-9_-]{8}$/.test(stem)) return true;
  return /-[0-9a-f]{12}$/.test(stem);
}

async function fromNetwork(ctx: WorkerContext, request: Request, timeout: number): Promise<Response> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeout);
  try {
    return await ctx.fetch(request, { signal: controller.signal });
  } finally {
    clearTimeout(timer);
  }
}

const isOffline = () => typeof navigator !== 'undefined' && navigator.onLine === false;

function requestPath(request: RequestInfo): string {
  const raw = typeof request === 'string' ? request : request.url;
  try {
    return new URL(raw).pathname;
  } catch {
    return '';
  }
}

/** The last good copy of this page, else the page that explains why there is none. */
async function lastKnown(ctx: WorkerContext, request: Request): Promise<Response | undefined> {
  return (
    (await protectedResponse(ctx, request, true)) ||
    (await runtimeResponse(ctx, request, 'page', { ignoreSearch: true })) ||
    (await runtimeResponse(ctx, ctx.offlinePage, 'page'))
  );
}

/**
 * Protected caches contain staged revisions too, so only their committed lookup may read them.
 * Scope lookups to the caches that can hold this route to avoid enumerating search caches on every
 * page or image request.
 */
async function runtimeResponse(
  ctx: WorkerContext,
  request: RequestInfo,
  route: Route,
  options?: CacheQueryOptions,
): Promise<Response | undefined> {
  const names = route === 'page'
    ? [ctx.names.pages, ctx.names.shell]
    : route === 'asset'
      ? [
          ctx.names.assets,
          ctx.names.shell,
          ...(requestPath(request).slice(ctx.scopePath.length).startsWith('pagefind/')
            ? (await ctx.caches.keys()).filter((name) => name.startsWith(ctx.names.offlineSearchPrefix))
            : []),
        ]
      : [ctx.names.pages, ctx.names.shell, ctx.names.assets];
  for (const name of names) {
    const response = await (await ctx.caches.open(name)).match(request, options);
    if (response) return response;
  }
  return undefined;
}

/** A promise held to the same deadline a fetch of our own would get; `null` when it passes. */
function beforeDeadline<T>(promise: Promise<T>, timeout: number): Promise<T | null> {
  let timer: ReturnType<typeof setTimeout>;
  const deadline = new Promise<null>((resolve) => {
    timer = setTimeout(() => resolve(null), timeout);
  });
  return Promise.race([promise, deadline]).finally(() => clearTimeout(timer));
}

/** Keep response bodies streaming to the reader while storage finishes within the event's lifetime. */
async function remember(
  ctx: WorkerContext,
  request: Request,
  response: Response,
  name: string,
  limit: number,
  event?: ExtendableEventLike,
): Promise<void> {
  const copy = response.clone();
  const stored = (async () => {
    const cache = await ctx.caches.open(name);
    await cache.put(request, copy);
    await trim(ctx.caches, name, limit);
  })().catch(() => {});
  if (event) event.waitUntil(stored);
  else await stored;
}

/** Pages: fresh when the network answers, the last copy when it does not. */
export async function pageResponse(
  ctx: WorkerContext,
  request: Request,
  preload?: Promise<Response | undefined>,
  event?: ExtendableEventLike,
): Promise<Response> {
  if (isOffline()) {
    const offered = await lastKnown(ctx, request);
    if (offered) return offered;
  }
  const timeout = ctx.timeouts.network;
  try {
    // A navigation is already in flight before this worker wakes: preload is that request, and
    // using it saves opening a second one. It still answers to the deadline that lets a slow
    // network fall back to the last good copy.
    let response = preload ? await beforeDeadline(preload, timeout) : undefined;
    // `event.preloadResponse` resolves to undefined wherever preload is unsupported or off, which
    // is not the same as missing the deadline: that still owes the reader a request of our own.
    if (response === undefined) response = await fromNetwork(ctx, request, timeout);
    else if (response === null) return (await lastKnown(ctx, request)) || fromNetwork(ctx, request, timeout);
    if (response.ok) {
      if (cacheable(response)) await remember(ctx, request, response, ctx.names.pages, PAGE_LIMIT, event);
      return response;
    }
    // A host in trouble is no better than a host that cannot be reached: an error body must not
    // replace a page that was read before. Its own 404 and 410 are answers, and stand.
    if (response.status >= 500) return (await lastKnown(ctx, request)) || response;
    return response;
  } catch (error) {
    const offered = await lastKnown(ctx, request);
    if (offered) return offered;
    throw error;
  }
}

/** Assets: whatever is cached, else the network, remembered for next time. */
export async function assetResponse(
  ctx: WorkerContext,
  request: Request,
  name: string,
  limit: number,
  event?: ExtendableEventLike,
): Promise<Response> {
  const cached = (await protectedResponse(ctx, request)) || (await runtimeResponse(ctx, request, 'asset'));
  if (cached) return cached;
  const response = await ctx.fetch(request);
  if (response.ok && cacheable(response)) {
    const size = Number(response.headers.get('content-length'));
    if (!Number.isFinite(size) || size <= MAX_RUNTIME_ASSET_BYTES) {
      await remember(ctx, request, response, name, limit, event);
    }
  }
  return response;
}

/** Mutable files: current when possible, any cached copy otherwise, and a network error last. */
export async function mutableResponse(ctx: WorkerContext, request: Request, event?: ExtendableEventLike): Promise<Response> {
  // JSON, stylesheets and feeds need their own exact resource, never an HTML offline document
  // or another query's representation. Protected resources remain visible only after commit.
  const cached = async () => (await protectedResponse(ctx, request)) || runtimeResponse(ctx, request, 'mutable');
  if (isOffline()) return (await cached()) || Response.error();
  try {
    const response = await fromNetwork(ctx, request, ctx.timeouts.network);
    if (response.ok && cacheable(response)) await remember(ctx, request, response, ctx.names.pages, PAGE_LIMIT, event);
    if (response.status >= 500) return (await cached()) || response;
    return response;
  } catch {
    return (await cached()) || Response.error();
  }
}

export function handleFetch(ctx: WorkerContext, event: FetchEventLike): void {
  const { request } = event;
  switch (classify(request, ctx.origin, ctx.scopePath)) {
    case 'page':
      event.respondWith(pageResponse(ctx, request, event.preloadResponse, event));
      return;
    case 'asset':
      event.respondWith(assetResponse(ctx, request, ctx.names.assets, ASSET_LIMIT, event));
      return;
    case 'mutable':
      event.respondWith(mutableResponse(ctx, request, event));
      return;
    case null:
      return;
  }
}
