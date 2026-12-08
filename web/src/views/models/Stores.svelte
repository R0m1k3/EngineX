<script lang="ts">
  // Emplacements des modèles : disques vus par le conteneur, nature, place,
  // débit mesuré, emplacement par défaut des téléchargements.
  import Gauge from '@lucide/svelte/icons/gauge';
  import X from '@lucide/svelte/icons/x';
  import Button from '../../lib/ui/Button.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import ProgressBar from '../../lib/ui/ProgressBar.svelte';
  import type { Tone } from '../../lib/ui/types';
  import { int, octets, stamp } from '../../lib/ui/format';
  import { toast } from '../../lib/ui/toast.svelte';
  import Note from '../settings/Note.svelte';
  import {
    measureStore, setDefaultStore, cancelMove, message,
    type Stores, type StoreMedia, type LocalModel,
  } from '../../lib/api';

  let {
    info,
    models,
    reload,
  }: { info: Stores; models: LocalModel[]; reload: () => Promise<void> } = $props();

  let measuring = $state('');
  let error = $state('');

  const mediaLabel: Record<StoreMedia, string> = { ssd: 'SSD', hdd: 'HDD', fuse: 'FUSE', unknown: 'inconnu' };
  const mediaTone: Record<StoreMedia, Tone> = { ssd: 'ok', hdd: 'neutral', fuse: 'warn', unknown: 'neutral' };
  const mbps = (n: number) => `${int(Math.round(n))} Mo/s`;

  const job = $derived(info.job);
  const moving = $derived(job?.kind === 'move' ? models.find((m) => m.id === job.model_id) : undefined);
  const target = $derived(info.stores.find((s) => s.id === job?.to));
  const fuse = $derived(info.stores.filter((s) => s.media === 'fuse'));
  const dflt = $derived(info.stores.find((s) => s.default));
  const best = $derived(info.stores.find((s) => s.id === info.suggested));
  const suggest = $derived(best && !best.default && best.read_mbps != null ? best : undefined);

  async function measure(id: string) {
    measuring = id;
    error = '';
    try {
      const m = await measureStore(id);
      toast(`Lecture ${mbps(m.read_mbps)}, écriture ${mbps(m.write_mbps)}.`, 'ok');
      await reload();
    } catch (e) {
      error = message(e);
    } finally {
      measuring = '';
    }
  }

  async function makeDefault(id: string) {
    error = '';
    try {
      await setDefaultStore(id);
      await reload();
    } catch (e) {
      error = message(e);
    }
  }

  async function cancel() {
    try {
      await cancelMove();
      await reload();
    } catch (e) {
      error = message(e);
    }
  }
</script>

<section class="st" aria-labelledby="st-h">
  <div class="head">
    <h2 id="st-h">Emplacements</h2>
    <p class="muted">Disques où les modèles sont rangés. Un modèle se charge d’autant plus vite que son disque lit vite.</p>
  </div>

  {#if error}<Note tone="danger">{error}</Note>{/if}
  {#if info.missing_default}
    <Note tone="danger">L’emplacement par défaut <span class="mono">{info.missing_default}</span> est absent (disque non monté) : les téléchargements sont refusés jusqu’à son retour ou au choix d’un autre emplacement.</Note>
  {/if}
  {#if fuse.length}
    <Note tone="warn"><span class="mono">{fuse.map((s) => s.id).join(', ')}</span> passe par le FUSE d’Unraid (<span class="mono">/mnt/user</span>), plus lent que le disque lui-même.</Note>
  {/if}
  {#if suggest}
    <Note tone="info">
      <strong>{suggest.name}</strong> lit le plus vite ({mbps(suggest.read_mbps ?? 0)}) mais n’est pas l’emplacement par défaut.
      {#snippet action()}<Button size="sm" onclick={() => makeDefault(suggest.id)}>Utiliser par défaut</Button>{/snippet}
    </Note>
  {/if}

  {#if job?.kind === 'move'}
    <div class="job" aria-live="polite">
      <div class="jl">
        <span>Déplacement de <strong>{moving?.file ?? 'modèle'}</strong> vers {target?.name ?? job.to}</span>
        <span class="num muted">{octets(job.done_bytes)} / {octets(job.total_bytes)}</span>
        <Button size="sm" variant="ghost" icon={X} onclick={cancel}>Annuler</Button>
      </div>
      <ProgressBar value={job.done_bytes} max={job.total_bytes} label="Déplacement" />
    </div>
  {/if}

  <table class="tbl">
    <thead>
      <tr><th>Emplacement</th><th>Disque</th><th>Place</th><th class="r">Lecture</th><th class="r">Modèles</th><th><span class="sr-only">Actions</span></th></tr>
    </thead>
    <tbody>
      {#each info.stores as s (s.id)}
        {@const pct = s.used_pct ?? 0}
        <tr>
          <td>
            <div class="name">
              <span class="nm"><strong>{s.name}</strong>{#if s.default}<Badge tone="ok">par défaut</Badge>{/if}</span>
              <span class="path">{s.id}{s.fs_type ? ` · ${s.fs_type}` : ''}</span>
            </div>
          </td>
          <td data-l="Disque"><Badge tone={mediaTone[s.media]}>{mediaLabel[s.media]}</Badge>{#if !s.writable}<span class="faint"> lecture seule</span>{/if}</td>
          <td data-l="Place">
            {#if s.free_bytes != null && s.total_bytes != null}
              <div class="space">
                <span class="num nw">{octets(s.free_bytes)} libres / {octets(s.total_bytes)}</span>
                <ProgressBar size="sm" value={pct} label="Occupation {Math.round(pct)} %"
                  tone={pct > info.full_pct ? 'danger' : pct > info.warn_pct ? 'warn' : 'accent'} />
              </div>
            {:else}<span class="faint">?</span>{/if}
          </td>
          <td class="r num" data-l="Lecture">
            {#if s.read_mbps != null}
              <span title="Écriture {mbps(s.write_mbps ?? 0)} · mesuré {stamp(s.measured_at)}{s.direct ? '' : ' · cache possible'}">{s.direct ? '' : '≈ '}{mbps(s.read_mbps)}</span>
            {:else}<span class="faint">non mesuré</span>{/if}
          </td>
          <td class="r num" data-l="Modèles">{s.models}{s.models ? ` · ${octets(s.models_bytes)}` : ''}</td>
          <td class="act">
            {#if !s.default && s.writable}
              <Button size="sm" variant="ghost" onclick={() => makeDefault(s.id)}>Par défaut</Button>
            {/if}
            <Button size="sm" icon={Gauge} busy={measuring === s.id} disabled={!!measuring || !!job || !s.writable}
              onclick={() => measure(s.id)} title="Écrit puis relit 1 Gio, puis l’efface">Mesurer</Button>
          </td>
        </tr>
      {/each}
    </tbody>
  </table>

  {#if info.stores.length === 1}
    <p class="muted hint">Pour ranger des modèles sur un autre disque (un SSD), montez un de ses dossiers dans <span class="mono">/stores/&lt;nom&gt;</span>, par exemple <span class="mono">/mnt/cache_app/enginex-models:/stores/ssd</span>, puis recréez le conteneur.</p>
  {/if}
  {#if dflt && !dflt.main && info.stores.length > 1}
    <p class="muted hint">Les nouveaux téléchargements vont dans <strong>{dflt.name}</strong>. Les modèles déjà présents restent où ils sont : « Déplacer » dans la liste ci-dessous.</p>
  {/if}
</section>

<style>
  .st { display: flex; flex-direction: column; gap: var(--s3); }
  .head { display: flex; flex-direction: column; gap: var(--s1); }
  h2 { margin: 0; font-size: var(--fs-md); font-weight: 600; }
  .muted { color: var(--muted); margin: 0; font-size: var(--fs-sm); }
  .hint { max-width: 75ch; }
  .mono { font-family: var(--mono); overflow-wrap: anywhere; }
  .tbl { width: 100%; border-collapse: collapse; font-size: var(--fs-sm); }
  .tbl th { text-align: left; font-weight: 400; color: var(--muted); padding: 0 var(--s4) var(--s2) 0; border-bottom: 1px solid var(--line); white-space: nowrap; }
  .tbl td { padding: var(--s3) var(--s4) var(--s3) 0; border-bottom: 1px solid var(--line); vertical-align: middle; }
  .tbl tbody tr:hover { background: none; }
  .r { text-align: right !important; }
  .num { font-variant-numeric: tabular-nums; }
  .tbl td.num, .nw { white-space: nowrap; }
  .name { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
  .nm { display: flex; align-items: center; gap: var(--s2); }
  .nm strong { font-weight: 600; }
  .path { color: var(--muted); font-family: var(--mono); overflow-wrap: anywhere; }
  .space { display: flex; flex-direction: column; gap: var(--s1); min-width: 160px; }
  .act { white-space: nowrap; text-align: right; padding-right: 0 !important; }
  .act :global(.btn + .btn) { margin-left: var(--s2); }
  .faint { color: var(--faint); }
  .job { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s3); border: 1px solid var(--line-strong); border-radius: var(--r); }
  .jl { display: flex; align-items: center; gap: var(--s3); flex-wrap: wrap; font-size: var(--fs-sm); }
  .jl > span:first-child { flex: 1; min-width: 0; overflow-wrap: anywhere; }

  @media (max-width: 767px) {
    .tbl thead { display: none; }
    .tbl, .tbl tbody, .tbl tr, .tbl td { display: block; width: auto; }
    .tbl tr { padding: var(--s3) 0; border-bottom: 1px solid var(--line); }
    .tbl td { border: 0; padding: 2px 0; text-align: left !important; }
    .tbl td[data-l] { display: flex; justify-content: space-between; gap: var(--s3); }
    .tbl td[data-l]::before { content: attr(data-l); color: var(--muted); }
    .act { text-align: left; padding-top: var(--s2) !important; }
  }
</style>
