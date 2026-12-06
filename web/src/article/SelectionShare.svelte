<script lang="ts">
  // The Share action floating near a selected passage. It lives on `document.body`, outside the
  // page's own markup, and is shown at a box the page hands it: it never reads the selection.
  import { announcer } from '../state/announcer.svelte';

  let { link }: { link: () => string } = $props();

  let element = $state<HTMLDivElement | null>(null);
  let anchor = $state<{ left: number; top: number; width: number; height: number } | null>(null);
  let left = $state(0);
  let top = $state(0);
  let label = $state('Share');
  let timer: ReturnType<typeof setTimeout> | undefined;

  const hidden = $derived(anchor === null);

  // Measured once shown: centered over the selection, kept inside the viewport, clearing sticky
  // headers and placing below on coarse touch screens so it avoids native copy callouts.
  $effect(() => {
    const box = anchor;
    if (!box || !element) return;
    const width = element.offsetWidth;
    const height = element.offsetHeight;
    let clearance = 0;
    for (const chrome of document.querySelectorAll<HTMLElement>('.top, .itemhead')) {
      const rect = chrome.getBoundingClientRect();
      if (rect.height > 0 && rect.top <= 1 && rect.bottom > clearance) clearance = rect.bottom;
    }
    const preferBelow =
      typeof window.matchMedia === 'function' && window.matchMedia('(pointer: coarse)').matches;
    const above = box.top - height - 10;
    const below = box.top + box.height + 10;
    const fitsBelow = below + height + 8 <= window.innerHeight;
    const viewportTop =
      preferBelow && fitsBelow
        ? below
        : above >= clearance + 8
          ? above
          : fitsBelow
            ? below
            : Math.max(clearance + 8, above);
    left = Math.max(8, Math.min(window.innerWidth - width - 8, box.left + box.width / 2 - width / 2)) + window.scrollX;
    top = Math.max(0, viewportTop + window.scrollY);
  });

  export function show(box: { left: number; top: number; width: number; height: number }): void {
    anchor = { left: box.left, top: box.top, width: box.width, height: box.height };
  }

  export function hide(): void {
    anchor = null;
  }

  export function shown(): boolean {
    return anchor !== null;
  }

  async function share(): Promise<void> {
    const url = link();
    try {
      const native = typeof navigator.share === 'function';
      if (native) await navigator.share({ title: document.title, url });
      else await navigator.clipboard.writeText(url);
      label = native ? 'Shared' : 'Copied';
      announcer.say(native ? 'Passage link shared' : 'Passage link copied');
    } catch (error) {
      if (error instanceof DOMException && error.name === 'AbortError') return;
      label = 'Copy failed';
      announcer.say('Could not copy passage link');
    }
    clearTimeout(timer);
    timer = setTimeout(() => (label = 'Share'), 1600);
  }

  $effect(() => () => clearTimeout(timer));
</script>

<div class="selection-share" bind:this={element} {hidden} style="left: {left}px; top: {top}px">
  <button type="button" onpointerdown={(event) => event.preventDefault()} onclick={() => void share()}>{label}</button>
</div>
