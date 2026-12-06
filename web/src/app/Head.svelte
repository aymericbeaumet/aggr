<script lang="ts">
  import type { HTMLMetaAttributes } from 'svelte/elements';
  import type { ClientPage } from '@aggr-model/ClientPage';
  let { page }: { page: ClientPage } = $props();
</script>

<svelte:head>
  <title>{page.head.title}</title>
  {#each page.head.meta as meta}<meta name={meta.name ?? undefined} property={meta.property ?? undefined} http-equiv={(meta.http_equiv ?? undefined) as HTMLMetaAttributes['http-equiv']} id={meta.id ?? undefined} content={meta.content} />{/each}
  {#each page.head.links as link}<link rel={link.rel} href={link.href} type={link.mime_type ?? undefined} title={link.title ?? undefined} sizes={link.sizes ?? undefined} />{/each}
</svelte:head>
