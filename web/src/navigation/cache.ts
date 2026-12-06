import type { ClientPage } from '@aggr-model/ClientPage';

/** A page as it came off the network. */
export type Fetched = { url: string; html: string };
export type Priority = 'high' | 'low';

/** Parsed page state kept across revisits so Back/Forward and tab switches skip DOMParser. */
export type ExtractedPage = { model: ClientPage; bodyHtml: string };

export type PageRecord = {
  time: number;
  page: Promise<Fetched>;
  /** The response, once it has arrived. Present together with `ready`. */
  fetched: Fetched | null;
  /** Whether the page has arrived. */
  ready: boolean;
  /** The page parsed ahead of time, taken by the first swap that uses it. */
  parsed: Document | null;
  /** The typed model and opaque body preserved for subsequent visits to the same page. */
  extracted: ExtractedPage | null;
};

export type CacheOptions = {
  /** Pages kept, least recently used first out. */
  limit?: number;
  /** A page fetched longer ago than this is fetched again rather than shown. */
  lifetime?: number;
  now?: () => number;
  /** Called once a page has arrived, while nothing waits on it. */
  onReady?: (key: string, record: PageRecord, page: Fetched) => void;
};

/**
 * Fetched pages by address. A page is remembered while it is fresh or still on its way. One
 * fetched longer ago than the lifetime may belong to an earlier build, so it is fetched again,
 * and its old copy stands in only when the network cannot answer. A failed request is forgotten.
 */
export class PageCache {
  private readonly pages = new Map<string, PageRecord>();
  readonly limit: number;
  readonly lifetime: number;
  private readonly now: () => number;
  private readonly onReady: CacheOptions['onReady'];

  constructor(
    private readonly request: (key: string, priority: Priority) => Promise<Fetched>,
    options: CacheOptions = {},
  ) {
    this.limit = options.limit ?? 24;
    this.lifetime = options.lifetime ?? 5 * 60_000;
    this.now = options.now ?? (() => Date.now());
    this.onReady = options.onReady;
  }

  get size(): number {
    return this.pages.size;
  }

  has(key: string): boolean {
    return this.pages.has(key);
  }

  peek(key: string): PageRecord | undefined {
    return this.pages.get(key);
  }

  keys(): string[] {
    return [...this.pages.keys()];
  }

  clear(): void {
    this.pages.clear();
  }

  /**
   * Seed an already-mounted page (such as the initial SSR landing document) into memory so
   * returning to it with Back or a tab tap swaps synchronously without a network request.
   */
  seed(key: string, url: string, extracted: ExtractedPage): PageRecord {
    const fetched: Fetched = { url, html: '' };
    const record: PageRecord = {
      time: this.now(),
      page: Promise.resolve(fetched),
      fetched,
      ready: true,
      parsed: null,
      extracted,
    };
    this.remember(key, record);
    return record;
  }

  /** The page at `key`: from memory while it is fresh or on its way, else from the network. */
  load(key: string, priority: Priority = 'high'): PageRecord {
    const cached = this.pages.get(key);
    if (cached && !(cached.ready && this.now() - cached.time >= this.lifetime)) {
      this.remember(key, cached);
      return cached;
    }
    const record = this.create(key, priority);
    if (cached) {
      record.page = record.page.catch(async () => {
        const fallback = await cached.page;
        record.time = cached.time;
        record.ready = true;
        record.fetched = fallback;
        record.extracted = cached.extracted;
        return fallback;
      });
    }
    record.page.catch(() => {
      if (this.pages.get(key) === record) this.pages.delete(key);
    });
    this.remember(key, record);
    return record;
  }

  private create(key: string, priority: Priority): PageRecord {
    const record: PageRecord = {
      time: this.now(),
      page: Promise.reject(new Error('unset')),
      fetched: null,
      ready: false,
      parsed: null,
      extracted: null,
    };
    record.page.catch(() => {});
    record.page = this.request(key, priority).then((page) => {
      record.fetched = page;
      record.ready = true;
      this.onReady?.(key, record, page);
      return page;
    });
    return record;
  }

  private remember(key: string, record: PageRecord): void {
    this.pages.delete(key);
    this.pages.set(key, record);
    while (this.pages.size > this.limit) {
      const first = this.pages.keys().next();
      if (first.done) break;
      this.pages.delete(first.value);
    }
  }
}
