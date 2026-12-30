<script lang="ts">
  import { poll } from '../../lib/poll';
  import { onDestroy } from 'svelte';
  import Layers from '@lucide/svelte/icons/layers';
  import Play from '@lucide/svelte/icons/play';
  import Plus from '@lucide/svelte/icons/plus';
  import Square from '@lucide/svelte/icons/square';
  import Star from '@lucide/svelte/icons/star';
  import { guardUnsaved } from '../../lib/unsaved';
  import { status, poll as refreshStatus, gpuRows } from '../shell/status.svelte';
  import { Input, Gauge, Select } from '../../lib/ui';
  import Copy from '@lucide/svelte/icons/copy';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import Power from '@lucide/svelte/icons/power';
  import Icon from '../../lib/ui/Icon.svelte';
  import Button from '../../lib/ui/Button.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import StatusDot from '../../lib/ui/StatusDot.svelte';
  import EmptyState from '../../lib/ui/EmptyState.svelte';
  import { confirmDialog, promptDialog } from '../../lib/ui/dialog.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import Note from '../settings/Note.svelte';
  import {
    presets, models, stopEngine, activatePreset, askedCtx, defaultPreset, tryPreset, driverName, copyPreset, deletePreset, refreshSources, ApiError, message,
    type Preset, type PresetDraft, type LocalModel,
  } from '../../lib/api';
  import PresetEditor from './PresetEditor.svelte';

  let list = $state<Preset[]>([]);
  let mods = $state<LocalModel[]>([]);
  let open = $state<number | null>(Number(location.hash.split('/')[1]) || null);
  let search = $state('');
  let drafts = $state.raw<Record<number, PresetDraft | undefined>>({});
  const dirty = $derived(open != null && !!drafts[open]);
  function remember(id: number, draft?: PresetDraft) {
    drafts = {...drafts, [id]: draft};
  }
  let generation = $state(0);
  let version = $state(0);
  let request = 0;
  let locked = $state(false);
  onDestroy(guardUnsaved(() => Object.values(drafts).some(Boolean)));
  let loaded = $state(false);
  let error = $state('');

  async function load() {
    const id = ++request;
    try {
      const [next, files] = await Promise.all([presets(), models()]);
      if (id !== request) return;
      if (dirty && !next.some(p => p.id === open)) {
        error = 'Ce preset a été supprimé dans une autre fenêtre.';
        return;
      }
      list = next;
      status.presets = next;
      mods = files;
      // Sélection par défaut : le preset chargé, sinon le premier.
      if (open === null || !list.some((p) => p.id === open)) open = (list.find((p) => p.active) ?? list[0])?.id ?? null;
      if (!dirty) version = list.find(p => p.id === open)?.revision ?? 0;
    } catch (e) {
      error = message(e);
    } finally {
      loaded = true;
    }
  }

  async function run(fn: () => Promise<unknown>, ok = '') {
    if (locked) return;
    locked = true;
    error = '';
    try {
      await fn();
      if (ok) toast(ok, 'ok');
      await Promise.all([load(), refreshStatus()]);
    } catch (e) {
      error = message(e);
    } finally { locked = false; }
  }

  // L'activation est une tâche en fond (elle attend la fin des requêtes
  // /v1 en cours) : son avancement s'affiche dans la barre du moteur.
  const started = 'Chargement lancé. Le preset par défaut reste inchangé.';

  async function activate(p: Preset) {
    error = '';
    try {
      await activatePreset(p.id);
      toast(started, 'ok');
    } catch (e) {
      if (e instanceof ApiError && e.code === 'nofit_confirm_required') {
        const ok = await confirmDialog(
          'Ce preset ne tient pas en VRAM : llama.cpp mettra des couches sur le processeur, beaucoup plus lent. Charger quand même ?',
          { title: 'Charger sans place en VRAM', confirm: 'Charger quand même' },
        );
        if (!ok) return;
        await run(() => activatePreset(p.id, true), started);
        return;
      }
      error = message(e);
      return;
    }
    await load();
  }

  // Dupliquer : nom demandé dans une modale (remplace prompt()).
  async function duplicate(p: Preset) {
    const name = await promptDialog('Nom de la copie', { title: 'Dupliquer le preset', value: `${p.name} (copie)`, confirm: 'Dupliquer', maxlength: 120 });
    if (name) await run(async () => { const r = await copyPreset(p.id, name); search = ''; open = r.id; }, `Copie « ${name} » créée.`);
  }

  async function remove(p: Preset) {
    const ok = await confirmDialog(
      `Supprimer le preset ${p.name} ?${p.active ? ' Le moteur sera arrêté après les requêtes en cours.' : ''}`,
      { title: 'Supprimer le preset', confirm: 'Supprimer', danger: true },
    );
    if (!ok) return;
    // Le modèle ne sert qu'à ce preset : proposer de libérer le disque.
    const m = modelOf(p);
    const alone = !!m && m.presets.every((id) => id === p.id);
    const withModel =
      alone &&
      (await confirmDialog(
        `Supprimer aussi le modèle ${m!.file} (${(m!.size_bytes / 1e9).toLocaleString('fr-FR', { maximumFractionDigits: 1 })} Go) ? Aucun autre preset ne s’en sert.`,
        { title: 'Supprimer le modèle', confirm: 'Supprimer le modèle', cancel: 'Garder le modèle', danger: true },
      ));
    let done = p.active ? 'Suppression lancée : le moteur s’arrête après les requêtes en cours.' : withModel ? 'Preset et modèle supprimés.' : 'Preset supprimé.';
    await run(async () => {
      const r = await deletePreset(p.id, withModel);
      if (r?.model_kept) done = 'Preset supprimé ; modèle gardé : un autre preset s’en sert comme brouillon.';
      toast(done, 'ok');
    });
  }

  const modelOf = (p: Preset) => mods.find((m) => m.id === p.model_id);

  const current = $derived(list.find(p => p.id === open));
  const filtered = $derived(list.filter(p => [p.name, p.engine, modelOf(p)?.file].join(' ').toLowerCase().includes(search.trim().toLowerCase())));
  const gpu = $derived(gpuRows(status.eng));
  function pick(id: number) {
    if (id === open) return;
    version = list.find(p => p.id === id)?.revision ?? 0;
    open = id;
  }
  async function saved(id: number) {
    remember(id);
    error = '';
    await Promise.all([load(),refreshStatus()]);
    generation++;
  }
  async function stop() {
    if (await confirmDialog('Les générations en cours seront interrompues. Le moteur restera arrêté, même si un essai est en cours.',{title:'Arrêter le moteur',confirm:'Arrêter',danger:true})) {
      await run(stopEngine,'Arrêt demandé.');
    }
  }
  async function trial(p: Preset) {
    if (!await confirmDialog(`EngineX réserve les cartes et teste « ${p.name} ». À la fin, il rétablit le moteur précédent, sauf si vous l’arrêtez.`, {title:p.trial_ready ? 'Vérifier le texte et les outils' : 'Mesurer la vitesse',confirm:'Essayer'})) return;
    await run(async () => { await tryPreset(p.id); location.hash = 'bench/speed'; });
  }
  // Réglages jamais vérifiés : l'essai charge le preset et le garde s'il réussit.
  async function verify(p: Preset) {
    if (!await confirmDialog(`EngineX n’a pas encore vérifié « ${p.name} » avec ces réglages. Il charge le preset, contrôle une réponse et un appel d’outil, puis le garde en service. En cas d’échec, il rétablit le moteur précédent.`, {title:'Vérifier puis charger',confirm:'Charger'})) return;
    await run(async () => { await tryPreset(p.id, true); location.hash = 'bench/speed'; });
  }
  onDestroy(poll(load, 10000));
</script>

<div class="presets">
  <header>
    <div><h1>Presets</h1><p>Un modèle, un moteur et ses réglages pour chaque usage.</p></div>
    <div class="head-actions">
      {#if status.eng && status.eng.state.state !== 'stopped'}<Button variant="ghost" icon={Square} onclick={stop} disabled={locked} aria-label="Arrêter le moteur"><span class="stop-text">Arrêter le moteur</span></Button>{/if}
      <Button icon={Plus} variant="primary" href="#models/local">Nouveau preset</Button>
    </div>
  </header>
  {#if error}<Note tone="danger">{error}</Note>{/if}
  {#if loaded && !list.length}
    <EmptyState icon={Layers} title="Aucun preset" text="EngineX crée le premier preset quand le modèle est téléchargé.">
      {#snippet action()}<Button href="#models/search">Chercher un modèle</Button>{/snippet}
    </EmptyState>
  {:else if current}
    {@const p = current}
    <div class="mobile">
      <Select label="Preset" value={p.id} options={list.map(t=>({value:t.id,label:t.name + (drafts[t.id] ? ' · modifié' : '') + (t.default ? ' · défaut' : '') + (t.loaded_engine ? ' · en service' : '')}))}
        onchange={e => { const id = Number(e.currentTarget.value); e.currentTarget.value = String(p.id); pick(id); }} />
    </div>
    <div class="split">
      <aside>
        <Input type="search" aria-label="Rechercher un preset" placeholder="Rechercher un preset" bind:value={search} />
        <div class="list">
          {#each filtered as t (t.id)}
            <button type="button" class:sel={p.id === t.id} aria-current={p.id === t.id ? 'true' : undefined} onclick={() => pick(t.id)}>
              <strong>{t.name}{drafts[t.id] ? ' · modifié' : ''}</strong>
              <span>{driverName(t.engine)} · {askedCtx(t).toLocaleString('fr-FR')}</span>
              {#if t.loaded_engine || t.default || t.sources.error}
                <span class="tags">
                  {#if t.loaded_engine}<StatusDot kind="ok" />{t.reload_needed ? 'À recharger' : 'En service'}{/if}
                  {#if t.default}<Icon icon={Star} size={13} /> Par défaut{/if}
                  {#if t.sources.error}<Badge tone="danger">Sources</Badge>{/if}
                </span>
              {/if}
            </button>
          {:else}<p>Aucun résultat</p>{/each}
        </div>
        {#if gpu.length}
          <div class="gpu"><h3>Mémoire graphique</h3><Gauge rows={gpu} size="lg" />
            <a href="#system">État du système</a>
          </div>
        {/if}
      </aside>
      {#key [p.id, version, generation].join('/')}
        <PresetEditor preset={p} model={modelOf(p)} models={mods} saved={() => saved(p.id)} previous={drafts[p.id]} changed={value => remember(p.id, value)}>
          {#snippet tools(blocked: boolean)}
            <Button icon={Copy} disabled={blocked || locked} onclick={() => duplicate(p)}>Dupliquer</Button>
            <Button variant="ghost" icon={RefreshCw} disabled={blocked || locked} label="Relire les sources" onclick={() => run(() => refreshSources(p.id), 'Sources relues.')} />
            <Button variant="ghost" icon={Trash2} disabled={blocked || locked} label="Supprimer" onclick={() => remove(p)} />
          {/snippet}
          {#snippet actions(blocked: boolean)}
            {@const wait = blocked || locked || !!status.eng?.trial}
            {@const loadable = !wait && (!p.unavailable || !!p.trial_ready)}
            <div class="choice">
              {#if p.default}<span class="tags"><Icon icon={Star} size={16}/> Par défaut</span>
              {:else}<Button variant="ghost" icon={Star} disabled={wait || !!p.unavailable} onclick={() => run(() => defaultPreset(p.id),'Les sessions sans choix explicite suivront ce preset.')}>Définir par défaut</Button>{/if}
              <a href="#bench/speed">Comparer</a>
            </div>
            <Button icon={Play} disabled={!loadable} onclick={() => trial(p)}>Essayer</Button>
            <Button icon={Power} disabled={!loadable} variant="primary" onclick={() => p.unavailable ? verify(p) : activate(p)}>{p.loaded_engine ? 'Recharger' : 'Charger'}</Button>
          {/snippet}
        </PresetEditor>
      {/key}
    </div>
  {/if}
</div>

<style>
  .presets { padding: clamp(16px,2.4vw,36px); width: 100%; max-width: 1330px; margin: 0 auto; }
  header, .choice, .tags, .head-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  header { justify-content: space-between; margin-bottom: 22px; }
  h1 { margin: 0; font-size: 26px; letter-spacing: -.025em; }
  p { color: var(--muted); margin: 4px 0 0; }
  .split { display:grid; grid-template-columns: minmax(220px,27%) minmax(0,1fr); border: 1px solid var(--line); border-radius: 10px; }
  aside { min-width: 0; padding: 16px 12px; background: var(--panel); border-radius: 10px 0 0 10px; }
  @media(min-width:981px) { .split :global(.pe) { border-left:1px solid var(--line); } }
  .list { margin-top: 14px; max-height: 58vh; overflow-y: auto; }
  button { display: grid; justify-items: start; justify-content: stretch; grid-template-columns: minmax(0,1fr); width: 100%; gap: 4px; padding: 13px 10px; border: 1px solid transparent; border-radius: 7px; color: var(--text); background: transparent; text-align: left; font-weight: normal; overflow-wrap: anywhere; }
  button:hover { background: var(--raised); }
  strong { font-size: 16px; font-weight: 600; }
  span { color: var(--muted); font-size: var(--fs-sm); }
  button.sel { background: color-mix(in srgb,var(--accent) 10%,var(--bg)); color: var(--accent); border-color: var(--accent); }
  .tags { font-size: 13px; color: var(--accent); gap: 5px; font-weight: 600; }
  .gpu { padding: 18px 8px 0; border-top: 1px solid var(--line); margin-top: 18px; }
  h3 { margin: 0 0 12px; font-size: 16px; }
  a { font-size: var(--fs-sm); }
  .gpu a { display: inline-block; margin-top: 12px; }
  .choice { margin-right: auto; gap: 16px; }
  .mobile { display:none; }
  @media(max-width: 980px) {
    aside { display:none; }
    .split { grid-template-columns: minmax(0,1fr); }
    .mobile { display: block; margin-bottom: 12px; }
    .mobile :global(select) { height: 44px; }
    .choice { width: 100%; justify-content: space-between; }
    .presets { padding: 12px; }
    header p {display:none;}
    .stop-text {display:none;}
    .head-actions :global(.btn) {min-height:44px;min-width:44px;}
    header {margin-bottom: 10px;}
    h1 { font-size:22px; }
  }
</style>
