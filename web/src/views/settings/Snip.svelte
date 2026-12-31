<script lang="ts">
  // Texte à coller dans un fichier ou un terminal. Sans HTTPS le navigateur refuse la
  // copie : un clic sélectionne tout.
  import Copy from '@lucide/svelte/icons/copy';
  import Check from '@lucide/svelte/icons/check';
  import Button from '../../lib/ui/Button.svelte';
  import { toast } from '../../lib/ui/toast.svelte';

  let { title, text }: { title: string; text: string } = $props();
  let copied = $state(false);

  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      copied = true;
      setTimeout(() => (copied = false), 2000);
    } catch {
      toast('Copie refusée par le navigateur : sélectionnez le texte à la main.', 'error');
    }
  }
</script>

<div class="snip">
  <div class="snip-h">
    <span class="mono">{title}</span>
    <Button size="sm" variant="ghost" icon={copied ? Check : Copy} onclick={copy}>{copied ? 'Copié' : 'Copier'}</Button>
  </div>
  <pre>{text}</pre>
</div>

<style>
  .snip { border: 1px solid var(--line); border-radius: var(--r); overflow: hidden; }
  .snip-h { display: flex; align-items: center; justify-content: space-between; height: 36px; padding: 0 var(--s1) 0 var(--s3); background: var(--panel); border-bottom: 1px solid var(--line); color: var(--muted); }
  .snip pre { margin: 0; padding: var(--s3); overflow-x: auto; white-space: pre-wrap; overflow-wrap: anywhere; user-select: all; line-height: 1.6; }
</style>
