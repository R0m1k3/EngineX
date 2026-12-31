<script lang="ts">
  // Messages écrits pendant que le modèle travaille, pas encore lus par lui.
  import { ApiError, message, type Waiting } from '../../lib/api';
  import ArrowUp from '@lucide/svelte/icons/arrow-up';
  import Pencil from '@lucide/svelte/icons/pencil';
  import X from '@lucide/svelte/icons/x';
  import IconButton from '../../lib/ui/IconButton.svelte';
  import { screen } from './phone.svelte';

  let { items, running, readable, send, edit, remove }: {
    items: Waiting[];
    running: boolean;
    /** Le modèle peut lire un message au milieu de ce tour. */
    readable: boolean;
    send: (m: Waiting) => void;
    edit: (m: Waiting) => void;
    remove: (m: Waiting) => void;
  } = $props();

  const PAUSED: Record<string, string> = {
    interrupted: 'En pause : tour arrêté',
    failed: 'En pause : tour en échec',
    blocked: 'En pause : le message d’avant n’est pas parti',
    restart: 'En pause : EngineX a redémarré',
  };
  function state(m: Waiting): string {
    if (m.sending) return 'Transmis, le modèle va le lire…';
    if (!m.held) return 'Partira quand le modèle aura fini';
    return PAUSED[m.held] ?? `Pas envoyé : ${message(new ApiError(409, m.held, null))}`;
  }
  const size = $derived(screen.phone ? 'lg' : 'sm');
</script>

<ul class:phone={screen.phone} aria-label="Messages en attente">
  {#each items as m (m.id)}
    <li>
      <div class="what">
        <p>{m.text || 'Image'}</p>
        <span class:held={!!m.held}>{state(m)}{m.images.length ? ` · ${m.images.length} image${m.images.length > 1 ? 's' : ''}` : ''}</span>
      </div>
      {#if !m.sending}
        {#if readable || !running}
          <IconButton icon={ArrowUp} {size} label={running ? 'Envoyer maintenant (coupe la réponse en cours)' : 'Envoyer'} onclick={() => send(m)} />
        {/if}
        <IconButton icon={Pencil} {size} label="Modifier" onclick={() => edit(m)} />
        <IconButton icon={X} {size} label="Retirer" onclick={() => remove(m)} />
      {/if}
    </li>
  {/each}
</ul>

<style>
  ul {
    list-style: none;
    width: calc(100% - 2 * var(--s6));
    max-width: 760px;
    max-height: 30vh;
    overflow-y: auto;
    margin: var(--s2) auto 0;
    padding: 0;
    border: 1px solid var(--line);
    border-radius: var(--r);
    background: var(--panel);
    flex: none;
  }
  li { display: flex; align-items: center; gap: var(--s1); padding: var(--s2) var(--s2) var(--s2) var(--s3); }
  li + li { border-top: 1px solid var(--line); }
  .what { flex: 1; min-width: 0; }
  p {
    margin: 0;
    font-size: var(--fs-sm);
    overflow-wrap: anywhere;
    white-space: pre-line;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    overflow: hidden;
  }
  span { font-size: var(--fs-sm); color: var(--muted); }
  .held { color: var(--warn); }
  ul.phone { width: auto; margin: var(--s2); }
</style>
