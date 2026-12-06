import { render as renderComponent } from 'svelte/server';
import type { RenderRequest } from '@aggr-model/RenderRequest';
import App from './app/App.svelte';
import { jsonScript } from './model/json';
import { urlFor } from './model/urls';

const attribute = (value: string) => value.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;');

export function render(request: RenderRequest): string {
  const { page } = request;
  const result = renderComponent(App, { props: { page, bodyHtml: request.body_html } });
  const language = attribute(page.site.language);
  const preloads = page.site.assets.imports
    .map((path) => `<link rel="modulepreload" href="${attribute(urlFor(page.base, path))}">`)
    .join('');
  const css = page.site.assets.css
    ? `<link rel="stylesheet" href="${attribute(urlFor(page.base, page.site.assets.css))}">`
    : '';
  const preferences = jsonScript('aggr-preferences', request.preference_rules ?? {});
  const bootstrap = `<script src="${attribute(request.bootstrap ?? urlFor(page.base, 'assets/app/bootstrap.js'))}"></script>`;
  const noscript = '<noscript><style>.progressive-image,.preview-image,.article-lead img{color:inherit}.preferences-controls{display:none}</style></noscript>';
  const pageScript = request.page_json !== undefined
    ? `<script id="aggr-page" type="application/json">${request.page_json}</script>`
    : jsonScript('aggr-page', page);
  const schema = request.schema ? jsonScript(null, request.schema, 'application/ld+json') : '';
  const src = page.site.assets.app;
  const script = src ? `<script type="module" src="${attribute(urlFor(page.base, src))}"></script>` : '';
  return `<!doctype html><html lang="${language}"><head><meta charset="utf-8">${preloads}${css}${preferences}${bootstrap}${noscript}${result.head}${pageScript}${schema}</head><body data-kind="${attribute(page.kind)}"><div id="app">${result.body}</div>${script}</body></html>`;
}
