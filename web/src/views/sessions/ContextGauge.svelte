<script lang="ts">
  // Place prise par la conversation : 100 % = résumé automatique.
  import type { Usage } from '../../lib/api';
  import FoldVertical from '@lucide/svelte/icons/fold-vertical';
  import Menu from '../../lib/ui/Menu.svelte';
  import { tooltip } from '../../lib/ui/tooltip';

  let { usage, busy, compact }: { usage: Usage; busy: boolean; compact: () => void } = $props();

  let button = $state<HTMLElement>();
  let open = $state(false);
  const used = $derived(usage.last?.totalTokens ?? 0);
  const limit = $derived(usage.compactAt ?? 0);
  const pct = $derived(limit ? Math.min(100, Math.round((100 * used) / limit)) : 0);
  const n = (v: number) => v.toLocaleString('fr-FR');
</script>

{#if limit}
  <button bind:this={button} class="ctx num" class:high={pct >= 85} aria-haspopup="menu" aria-expanded={open}
    aria-label="Contexte utilisé : {pct} %" use:tooltip={open ? null : 'Contexte utilisé'} onclick={() => (open = !open)}>
    <svg viewBox="0 0 18 18" width="18" height="18" aria-hidden="true">
      <circle cx="9" cy="9" r="7" />
      <circle class="on" cx="9" cy="9" r="7" pathLength="100" stroke-dasharray="{pct} 100" />
    </svg>{pct} %
  </button>
  <Menu side="top" bind:open anchor={button} label="Contexte de la conversation"
    note={`${n(used)} jetons sur ${n(limit)} avant le résumé automatique. Contexte du modèle : ${n(usage.contextWindow ?? 0)}.`}
    items={[{ label: 'Résumer maintenant', icon: FoldVertical, onclick: compact, disabled: busy }]} />
{/if}

<style>
  .ctx {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 30px;
    min-height: 0;
    padding: 0 var(--s2);
    border: 0;
    border-radius: 15px;
    background: none;
    color: var(--muted);
    font: inherit;
    font-size: var(--fs-sm);
    font-weight: 400;
    white-space: nowrap;
    filter: none;
    cursor: pointer;
  }
  .ctx:hover { background: var(--raised); color: var(--text); }
  svg { transform: rotate(-90deg); flex: none; }
  circle { fill: none; stroke: var(--line-strong); stroke-width: 2.5; }
  .on { stroke: var(--accent); }
  .high .on { stroke: var(--warn); }
  @media (max-width: 767px) {
    .ctx { height: 40px; }
  }
</style>
