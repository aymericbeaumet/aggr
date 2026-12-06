import { describe, expect, it } from "../../test/browser";
import { cacheNames, SHELL_REVISION, stale } from './caches';
import { harness, scope, tick } from './harness';
import { isBuildMessage, isOfflineStatus, parsePageMessage, validOfflineCount } from './messages';
import type { ClientLike, MessageEventLike } from './types';
import { createWorker, lifecycle } from './worker';

const message = (data: unknown, url: string | null = scope) => {
  const posted: unknown[] = [];
  const waited: Promise<unknown>[] = [];
  const source: ClientLike = { ...(url === null ? {} : { url }), postMessage: (value) => posted.push(value) };
  const event: MessageEventLike = { data, source, waitUntil: (promise) => waited.push(promise) };
  return { event, posted, settle: () => Promise.all(waited) };
};

describe('parsePageMessage', () => {
  it('accepts the four page messages and validates the count', () => {
    expect(parsePageMessage({ type: 'claim' })).toEqual({ type: 'claim' });
    expect(parsePageMessage({ type: 'AGGR_OFFLINE_GET_STATUS' })).toEqual({ type: 'AGGR_OFFLINE_GET_STATUS' });
    expect(parsePageMessage({ type: 'AGGR_GET_BUILD', extra: 1 })).toEqual({ type: 'AGGR_GET_BUILD' });
    expect(parsePageMessage({ type: 'AGGR_OFFLINE_CONFIG', count: 30 })).toEqual({ type: 'AGGR_OFFLINE_CONFIG', count: 30 });
    for (const count of [-1, 1.5, 1001, '30', undefined, Number.NaN]) {
      expect(parsePageMessage({ type: 'AGGR_OFFLINE_CONFIG', count })).toBeNull();
      expect(validOfflineCount(count)).toBe(false);
    }
    expect(parsePageMessage({ type: 'AGGR_OTHER' })).toBeNull();
    expect(parsePageMessage('claim')).toBeNull();
    expect(parsePageMessage(null)).toBeNull();
  });
});

describe('cache names', () => {
  it('namespace one installation and mark only its unused caches stale', () => {
    const names = cacheNames(scope, 'v1');
    expect(names.namespace).toBe('aggr:%2Farchive%2F:');
    expect(names.shell).toBe('aggr:%2Farchive%2F:shell-v1');
    expect(stale(names, 'aggr:%2Farchive%2F:shell-v0')).toBe(true);
    expect(stale(names, 'aggr:%2Farchive%2F:legacy')).toBe(true);
    expect(stale(names, 'aggr:%2Fother%2F:shell-v0')).toBe(false);
    for (const name of [names.shell, names.pages, names.assets, names.offlinePages, names.legacyOfflinePages, names.offlineRevisions, names.offlineSettings, `${names.offlineSearchPrefix}${'a'.repeat(64)}`]) {
      expect(stale(names, name)).toBe(false);
    }
  });
});

describe('messages', () => {
  it('answers the build versions and the offline status to a page in scope', async () => {
    const { ctx } = harness();
    const handlers = lifecycle(ctx);
    const build = message({ type: 'AGGR_GET_BUILD' });
    handlers.message(build.event);
    expect(build.posted).toEqual([{ type: 'AGGR_BUILD', app_version: 'app', content_version: 'content' }]);
    expect(isBuildMessage(build.posted[0])).toBe(true);
    const status = message({ type: 'AGGR_OFFLINE_GET_STATUS' });
    handlers.message(status.event);
    await status.settle();
    expect(status.posted).toHaveLength(1);
    expect(isOfflineStatus(status.posted[0])).toBe(true);
    expect(status.posted[0]).toMatchObject({ requested: 0, saved: [], downloading: false, search: { phase: 'disabled' } });
  });

  it('ignores pages outside the scope and unknown data, but claims for anyone', async () => {
    const { ctx, claims } = harness();
    const handlers = lifecycle(ctx);
    const foreign = message({ type: 'AGGR_GET_BUILD' }, 'https://reader.invalid/other/');
    handlers.message(foreign.event);
    const anonymous = message({ type: 'AGGR_GET_BUILD' }, null);
    handlers.message(anonymous.event);
    handlers.message({ data: { type: 'AGGR_GET_BUILD' }, source: null, waitUntil: () => {} });
    handlers.message(message('AGGR_GET_BUILD').event);
    expect(foreign.posted).toEqual([]);
    expect(anonymous.posted).toEqual([]);
    const claim = message({ type: 'claim' }, 'https://reader.invalid/other/');
    handlers.message(claim.event);
    await claim.settle();
    expect(claims()).toBe(1);
  });

  it('configures downloads from AGGR_OFFLINE_CONFIG and broadcasts the result', async () => {
    const { ctx, messages } = harness();
    const handlers = lifecycle(ctx);
    const invalid = message({ type: 'AGGR_OFFLINE_CONFIG', count: 5000 });
    handlers.message(invalid.event);
    await invalid.settle();
    expect(ctx.state.configurationCount).toBeNull();
    const config = message({ type: 'AGGR_OFFLINE_CONFIG', count: 1 });
    handlers.message(config.event);
    await config.settle();
    const last = messages.filter(isOfflineStatus).at(-1);
    expect(last).toMatchObject({ requested: 1, total: 1, downloading: false, search: { phase: 'ready' } });
    expect(last?.saved.map((item) => item.title)).toEqual(['Newest']);
  });
});

describe('activation', () => {
  it('activates without optional navigation preload when the browser rejects it', async () => {
    const { env, claims } = harness();
    env.navigationPreload = { enable: async () => { throw new Error('unsupported'); } };
    const ctx = createWorker(env).context;
    const waited: Promise<unknown>[] = [];
    lifecycle(ctx).activate({ waitUntil: (promise) => waited.push(promise) });
    await expect(Promise.all(waited)).resolves.toBeDefined();
    expect(claims()).toBe(1);
    expect(ctx.state.configurationCount).toBe(0);
  });

  it('uses the configured default when the persisted offline count is corrupt', async () => {
    const { ctx, storage } = harness({ config: { offline_count: 1 } });
    await (await storage.open(ctx.names.offlineSettings)).put(`${scope}__offline_count`, new Response('not a count'));
    const waited: Promise<unknown>[] = [];
    lifecycle(ctx).activate({ waitUntil: (promise) => waited.push(promise) });
    await Promise.all(waited);
    expect(ctx.state.configurationCount).toBe(1);
  });

  it('removes a failed install cache while preserving the previous working shell', async () => {
    const { ctx, storage, state } = harness({ config: { precache: [
      { url: 'offline.html', revision: 'new', required: true },
      { url: 'missing.css', revision: 'new', required: true },
    ] } });
    const previous = `${ctx.names.namespace}shell-previous`;
    await (await storage.open(previous)).put(`${scope}offline.html`, new Response('working shell'));
    state.network = async (url) => url.endsWith('missing.css') ? new Response('missing', { status: 404 }) : new Response(url);
    const waited: Promise<unknown>[] = [];
    lifecycle(ctx).install({ waitUntil: (promise) => waited.push(promise) });
    await expect(Promise.all(waited)).rejects.toThrow();
    expect(await storage.keys()).not.toContain(ctx.names.shell);
    expect(await (await (await storage.open(previous)).match(`${scope}offline.html`))?.text()).toBe('working shell');
  });

  it('preserves a pre-existing shell when installation of that same version is retried', async () => {
    const { ctx, storage, state } = harness({ config: { precache: [
      { url: 'offline.html', revision: 'same', required: true },
      { url: 'missing.css', revision: 'same', required: true },
    ] } });
    await (await storage.open(ctx.names.shell)).put(`${scope}offline.html`, new Response('working shell', {
      headers: { [SHELL_REVISION]: 'same' },
    }));
    state.offline = true;
    const waited: Promise<unknown>[] = [];
    lifecycle(ctx).install({ waitUntil: (promise) => waited.push(promise) });
    await expect(Promise.all(waited)).rejects.toThrow();
    expect(await (await (await storage.open(ctx.names.shell)).match(`${scope}offline.html`))?.text()).toBe('working shell');
  });

  it('enables preload, drops stale caches, claims clients and restores the persisted count', async () => {
    const { ctx, storage, claims, preloadEnabled, messages } = harness();
    const handlers = lifecycle(ctx);
    await storage.open(`${ctx.names.namespace}shell-old`);
    await storage.open('aggr:%2Fother%2F:shell-old');
    await storage.open(ctx.names.pages);
    await (await storage.open(ctx.names.offlineSettings)).put(`${scope}__offline_count`, new Response('2'));
    const waited: Promise<unknown>[] = [];
    handlers.activate({ waitUntil: (promise) => waited.push(promise) });
    await Promise.all(waited);
    await ctx.state.configurationTask;
    expect(preloadEnabled()).toBe(true);
    expect(claims()).toBe(1);
    const names = await storage.keys();
    expect(names).not.toContain(`${ctx.names.namespace}shell-old`);
    expect(names).toContain('aggr:%2Fother%2F:shell-old');
    expect(names).toContain(ctx.names.pages);
    expect(ctx.state.configurationCount).toBe(2);
    expect(messages.filter(isOfflineStatus).at(-1)?.saved).toHaveLength(2);
  });

  it('falls back to the build default when nothing is persisted, and installs the shell', async () => {
    const { ctx, storage, requests } = harness({ config: { offline_count: 1 } });
    const handlers = lifecycle(ctx);
    const installs: Promise<unknown>[] = [];
    handlers.install({ waitUntil: (promise) => installs.push(promise) });
    await Promise.all(installs);
    expect(await (await storage.open(ctx.names.shell)).match(scope)).toBeTruthy();
    expect(requests).toEqual([scope]);
    const waited: Promise<unknown>[] = [];
    handlers.activate({ waitUntil: (promise) => waited.push(promise) });
    await Promise.all(waited);
    await ctx.state.configurationTask;
    expect(ctx.state.configurationCount).toBe(1);
    await expect((await storage.open(ctx.names.offlineSettings)).match(`${scope}__offline_count`)).resolves.toBeTruthy();
  });

  it('copies an unchanged shell response and fetches one whose revision moved', async () => {
    const style = 'assets/style-aaaaaaaaaaaa.css';
    const { ctx, storage, requests } = harness({
      config: {
        precache: [
          { url: 'offline.html', revision: 'same', required: true },
          { url: style, revision: 'new', required: true },
        ],
      },
    });
    const old = await storage.open(`${ctx.names.namespace}shell-old`);
    await old.put(`${scope}offline.html`, new Response('kept', { headers: { [SHELL_REVISION]: 'same' } }));
    await old.put(`${scope}${style}`, new Response('stale', { headers: { [SHELL_REVISION]: 'old' } }));
    const installs: Promise<unknown>[] = [];
    lifecycle(ctx).install({ waitUntil: (promise) => installs.push(promise) });
    await Promise.all(installs);
    expect(requests).toEqual([`${scope}${style}`]);
    const shell = await storage.open(ctx.names.shell);
    expect(await (await shell.match(`${scope}offline.html`))?.text()).toBe('kept');
    expect((await shell.match(`${scope}${style}`))?.headers.get(SHELL_REVISION)).toBe('new');
  });

  it('tolerates optional shell resources that fail', async () => {
    const { ctx, state } = harness({
      config: { precache: [{ url: 'offline.html', revision: 'r', required: true }, { url: 'optional.css', revision: 'r', required: false }] },
    });
    state.network = async (url) => (url.endsWith('optional.css') ? new Response('nope', { status: 500 }) : new Response(url));
    const installs: Promise<unknown>[] = [];
    lifecycle(ctx).install({ waitUntil: (promise) => installs.push(promise) });
    await expect(Promise.all(installs)).resolves.toBeDefined();
  });

  it('activates without waiting for offline downloads and sweeps stale pagefind assets', async () => {
    const { ctx, storage, state } = harness({ config: { offline_count: 1 } });
    const oldVersion = 'b'.repeat(64);
    const currentVersion = ctx.config.search_manifest.version;
    const assets = await storage.open(ctx.names.assets);
    await assets.put(`${scope}pagefind/${oldVersion}/pagefind.js`, new Response('old'));
    await assets.put(`${scope}pagefind/${currentVersion}/pagefind.js`, new Response('current'));
    await assets.put(`${scope}assets/images/${'1'.repeat(40)}.webp`, new Response('image'));
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    state.network = async (url) => {
      await gate;
      return new Response(url);
    };
    const waited: Promise<unknown>[] = [];
    lifecycle(ctx).activate({ waitUntil: (promise) => waited.push(promise) });
    const settled = await Promise.race([Promise.all(waited).then(() => true), tick().then(() => false)]);
    expect(settled).toBe(true);
    const remaining = (await assets.keys()).map((key) => key.url);
    expect(remaining).not.toContain(`${scope}pagefind/${oldVersion}/pagefind.js`);
    expect(remaining).toContain(`${scope}pagefind/${currentVersion}/pagefind.js`);
    expect(remaining).toContain(`${scope}assets/images/${'1'.repeat(40)}.webp`);
    release();
    await ctx.state.configurationTask;
  });
});

describe('createWorker', () => {
  it('wires the handlers over a fresh context', async () => {
    const { env } = harness();
    const worker = createWorker(env);
    expect(worker.context.names.shell).toBe('aggr:%2Farchive%2F:shell-build');
    const build = message({ type: 'AGGR_GET_BUILD' });
    worker.message(build.event);
    expect(build.posted).toHaveLength(1);
    await tick();
  });
});
