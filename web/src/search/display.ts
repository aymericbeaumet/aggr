import type { ClientRow } from '@aggr-model/ClientRow';
import type { PagefindResult } from './types';

/**
 * The row a result draws. Display metadata travels hex-encoded in a zero-weight Pagefind
 * field, so provider names and JSON keys can never become search terms; decoded, it is the
 * same `ClientRow` the feed renders.
 */

const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

/** Whether a decoded value has what `Row` and `Metadata` dereference. */
export function isClientRow(value: unknown): value is ClientRow {
  if (!isObject(value)) return false;
  if (!['path', 'url', 'link', 'title', 'excerpt', 'age_band'].every((key) => typeof value[key] === 'string')) return false;
  if (value.language !== null && typeof value.language !== 'string') return false;
  if (value.category !== null && typeof value.category !== 'string') return false;
  if (!Array.isArray(value.labels) || !value.labels.every((label) => isObject(label) && typeof label.slug === 'string' && typeof label.name === 'string')) return false;
  const preview = value.preview;
  if (preview !== null) {
    if (!isObject(preview) || typeof preview.url !== 'string' || typeof preview.width !== 'number' || typeof preview.height !== 'number') return false;
    if (!isObject(preview.placeholder) || typeof preview.placeholder.data_url !== 'string') return false;
  }
  const metadata = value.metadata;
  if (!isObject(metadata)) return false;
  if (!['original', 'date', 'source_slug', 'source_query', 'source_display', 'source_title'].every((key) => typeof metadata[key] === 'string')) return false;
  return Array.isArray(metadata.feed_sources) && Array.isArray(metadata.discussions);
}

const utf8 = new TextDecoder();

function nibble(code: number): number {
  if (code >= 48 && code <= 57) return code - 48;
  if (code >= 97 && code <= 102) return code - 87;
  if (code >= 65 && code <= 70) return code - 55;
  return -1;
}

function decode(result: PagefindResult): ClientRow | null {
  try {
    const hex = result.meta?.aggr_display || '';
    const length = hex.length;
    if (!length || (length & 1) !== 0) return null;
    const bytes = new Uint8Array(length >>> 1);
    for (let i = 0, out = 0; i < length; i += 2, out += 1) {
      const hi = nibble(hex.charCodeAt(i));
      const lo = nibble(hex.charCodeAt(i + 1));
      if (hi < 0 || lo < 0) return null;
      bytes[out] = (hi << 4) | lo;
    }
    const value: unknown = JSON.parse(utf8.decode(bytes));
    return isClientRow(value) ? value : null;
  } catch {
    return null;
  }
}

const rows = new WeakMap<PagefindResult, ClientRow | null>();

/** The row of a hydrated result, decoded once per result snapshot. */
export function displayRow(result: PagefindResult): ClientRow | null {
  let row = rows.get(result);
  if (row === undefined) rows.set(result, (row = decode(result)));
  return row;
}

/** Pagefind's excerpt as text: its `<mark>`s and any other markup gone, entities decoded. */
export function excerptText(html: string): string {
  // Template contents stay inert; only their text leaves this detached fragment.
  const template = document.createElement('template');
  template.innerHTML = html;
  return (template.content.textContent || '').replace(/\s+/g, ' ').trim();
}

/**
 * The row to draw for a result of one query: the decoded row, with Pagefind's excerpt in
 * place of the article's own when the query matched something in it. An excerpt that
 * highlights nothing (a query of filters alone, or one that matched the metadata) says less
 * than the article's summary, which the feed row shows too.
 */
export function resultRow(result: PagefindResult): ClientRow | null {
  const row = displayRow(result);
  if (!row) return null;
  const excerpt = result.excerpt;
  if (!excerpt || !excerpt.includes('<mark')) return row;
  const text = excerptText(excerpt);
  return text ? { ...row, excerpt: text } : row;
}
