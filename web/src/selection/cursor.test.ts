import { describe, expect, it } from "../../test/browser";
import { cursorKey, cursorRow, readCursor, stepIndex, writeCursor } from './cursor';

class MemoryStore {
  private map = new Map<string, string>();
  get length() {
    return this.map.size;
  }
  key(index: number) {
    return Array.from(this.map.keys())[index] ?? null;
  }
  getItem(key: string) {
    return this.map.get(key) ?? null;
  }
  setItem(key: string, value: string) {
    this.map.set(key, value);
  }
  removeItem(key: string) {
    this.map.delete(key);
  }
}

describe('cursorKey', () => {
  it('scopes the key to the site and the address without its fragment', () => {
    expect(cursorKey('/reads/', 'https://x.test/reads/page/2/?feed-page=2#top')).toBe(
      `aggr:list-cursor:${encodeURIComponent('/reads/')}:${encodeURIComponent('https://x.test/reads/page/2/?feed-page=2')}`,
    );
  });
});

describe('read and write', () => {
  it('round-trips the selected URL and ignores junk', () => {
    const store = new MemoryStore();
    expect(readCursor(store, 'k')).toBeNull();
    expect(writeCursor(store, 'k', 'https://x.test/items/a/')).toBe(true);
    expect(readCursor(store, 'k')).toBe('https://x.test/items/a/');
    store.setItem('k', '{"url":1}');
    expect(readCursor(store, 'k')).toBeNull();
    store.setItem('k', '{');
    expect(readCursor(store, 'k')).toBeNull();
  });

  it('reports a store that refuses', () => {
    const store = {
      getItem: () => null,
      setItem: () => {
        throw new Error('quota');
      },
    };
    expect(writeCursor(store, 'k', 'u')).toBe(false);
  });

  it('bounds cursor keys in storage without removing unrelated keys', () => {
    const store = new MemoryStore();
    store.setItem('other:key', 'keep');
    for (let i = 0; i < 80; i++) {
      expect(writeCursor(store, `aggr:list-cursor:%2F:page-${i}`, `https://x.test/items/${i}/`)).toBe(true);
    }
    expect(store.getItem('other:key')).toBe('keep');
    expect(store.length).toBe(65);
    expect(readCursor(store, 'aggr:list-cursor:%2F:page-79')).toBe('https://x.test/items/79/');
  });
});

describe('stepIndex', () => {
  it('starts at the first row and holds at the ends', () => {
    expect(stepIndex(-1, 1, 3)).toBe(0);
    expect(stepIndex(-1, -1, 3)).toBe(0);
    expect(stepIndex(0, -1, 3)).toBe(0);
    expect(stepIndex(2, 1, 3)).toBe(2);
    expect(stepIndex(1, 1, 3)).toBe(2);
    expect(stepIndex(0, 1, 0)).toBe(-1);
  });
});

describe('cursorRow', () => {
  it('resolves the item page against the site root', () => {
    const row = cursorRow(
      {
        path: 'items/blog/2026/09/a',
        url: 'items/blog/a/',
        link: 'https://blog.example/a',
        title: 'A',
        language: null,
        excerpt: '',
        age_band: 'h24',
        category: null,
        labels: [],
        preview: null,
        metadata: {
          original: 'https://blog.example/a',
          date: '2026-09-30T00:00:00+00:00',
          source_slug: 'blog',
          source_query: 'blog',
          source_display: 'blog.example',
          source_title: 'Blog',
          feed_sources: [],
          is_aggregated: false,
          word_count: 0,
          reading_minutes: 0,
          discussions: [{ name: 'hackernews', url: 'https://news.ycombinator.com/item?id=1' }],
        },
      },
      'https://x.test/reads/',
    );
    expect(row.href).toBe('https://x.test/reads/items/blog/a/');
    expect(row.discussions).toEqual([{ name: 'hackernews', href: 'https://news.ycombinator.com/item?id=1' }]);
  });
});
