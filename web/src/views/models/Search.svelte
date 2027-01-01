<script lang="ts">
  import { gb, int, octets } from '../../lib/ui/format';
  import SearchIcon from '@lucide/svelte/icons/search';
  import ArrowLeft from '@lucide/svelte/icons/arrow-left';
  import Download from '@lucide/svelte/icons/download';
  import Lock from '@lucide/svelte/icons/lock';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Button from '../../lib/ui/Button.svelte';
  import Input from '../../lib/ui/Input.svelte';
  import Select from '../../lib/ui/Select.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import Icon from '../../lib/ui/Icon.svelte';
  import EmptyState from '../../lib/ui/EmptyState.svelte';
  import { confirmDialog } from '../../lib/ui/dialog.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import type { Tone } from '../../lib/ui/types';
  import Note from '../settings/Note.svelte';
  import {
    hfLibraries, hfSearch, hfRepo, hfFit, models, startDownload, downloadDraft, stores, message, VERDICT,
    type DraftFile, type FileSpec, type LocalModel, type RepoHit, type RepoInfo, type FitResult, type Verdict,
  } from '../../lib/api';

  let text = $state('');
  let engine = $state('all');
  let selected = $state<RepoHit | null>(null);
  const local = [
    ['llama.cpp', 'llama.cpp'], ['maxwell', 'Maxwell'], ['strata', 'Strata'],
    ['ik_llama.cpp', 'ik_llama.cpp'], ['qengine', 'QEngine'],
  ];
  const external = [
    ['basalt', 'Basalt'], ['exllamav2', 'ExLlamaV2'], ['koboldcpp', 'KoboldCpp'],
    ['ktransformers', 'KTransformers'], ['llamafile', 'llamafile'], ['lmstudio', 'LM Studio'],
    ['mistral.rs', 'mistral.rs'], ['ollama', 'Ollama'], ['sglang', 'SGLang'],
    ['tabbyapi', 'TabbyAPI'], ['tensorrt-llm', 'TensorRT-LLM'], ['tgi', 'Text Generation Inference'],
    ['vllm', 'vLLM'],
  ];
  const formats = [
    ['exl2', 'EXL2'], ['gguf', 'GGUF'], ['mlx', 'MLX'], ['onnx', 'ONNX'], ['openvino', 'OpenVINO'],
    ['safetensors', 'Safetensors'], ['transformers', 'Transformers'],
  ];
  let libraries = $state(formats);
  hfLibraries().then(rows => {
    const choices = new Map(formats.map(([id, label]) => [id, label] as const));
    const known = new Set([...local, ...external].map(([id]) => id));
    for (const row of rows) if (!known.has(row.id) && !choices.has(row.id)) choices.set(row.id, row.label);
    libraries = [...choices].sort((a, b) => a[1].localeCompare(b[1], 'fr'));
  }).catch(() => {});
  let serial = 0;
  let installing = $state(false);
  let queued = $state(false);
  function filter(value: string) {
    engine = value;
    void search();
  }
  async function installVenus(hit: RepoHit) {
    const destination = store || undefined;
    if (!await confirmDialog('EngineX téléchargera 46,16 Go de fichiers KF4 et, si nécessaire, 866 Mo pour QEngine. Un preset sera créé sans changer le modèle en service.', {title: 'Installer Agent-Venus avec QEngine', confirm: 'Installer'})) return;
    installing = true;
    error = '';
    try {
      await startDownload(hit.repo, 'KF4', null, destination);
      queued = true;
      toast('Agent-Venus ajouté aux téléchargements.', 'ok');
    } catch (err) {
      error = message(err);
    } finally { installing = false; }
  }
  // Modèles déjà sur le disque : la fiche mène à leurs presets.
  let locals = $state<LocalModel[]>([]);
  const readLocals = () => models().then((rows) => (locals = rows)).catch(() => {});
  void readLocals();
  const installed = (repo: string, file?: string) => locals.some((m) => m.repo === repo && (!file || m.file === file));
  let hits = $state<RepoHit[]>([]);
  let searched = $state(false);
  let info = $state<RepoInfo | null>(null);
  let error = $state('');
  let busy = $state(false);
  let ctx = $state(65536);
  let kv = $state('q8_0');
  let mmproj = $state<string | null>(null);
  let fits = $state<Record<string, FitResult | string>>({});

  async function search(e?: SubmitEvent) {
    e?.preventDefault();
    const id = ++serial;
    selected = null;
    hits = [];
    searched = false;
    busy = true;
    error = '';
    info = null;
    try {
      const results = await hfSearch(text.trim(), engine);
      if (id !== serial) return;
      hits = results;
      searched = true;
    } catch (err) {
      if (id === serial) error = message(err);
    } finally {
      if (id === serial) busy = false;
    }
  }

  async function open(hit: RepoHit) {
    const id = ++serial;
    queued = false;
    error = '';
    void readLocals();
    if (hit.kind === 'venus' || hit.kind === 'profile') { selected = hit; return; }
    const repo = hit.repo;
    fits = {};
    try {
      const details = await hfRepo(repo);
      if (id !== serial) return;
      info = details;
      mmproj = info.mmproj[0]?.name ?? null;
      loadFits();
    } catch (err) {
      if (id === serial) error = message(err);
    }
  }

  async function loadFits() {
    if (!info) return;
    const r = info;
    fits = {};
    for (const g of r.groups) {
      hfFit(r.repo, g.files[0].name, ctx, kv, mmproj ?? undefined)
        .then((f) => (fits[g.quant] = f))
        .catch((err) => (fits[g.quant] = message(err)));
    }
  }

  // Emplacement des téléchargements : celui par défaut, modifiable ici.
  let storeOptions = $state<{ value: string; label: string }[]>([]);
  let store = $state('');
  stores()
    .then((v) => {
      storeOptions = v.stores
        .filter((s) => s.writable)
        .map((s) => ({ value: s.id, label: `${s.name}${s.free_bytes != null ? ` (${octets(s.free_bytes)} libres)` : ''}` }));
      store = v.stores.find((s) => s.default)?.id ?? '';
    })
    .catch(() => {});

  async function queue(label: string, start: () => Promise<unknown>) {
    error = '';
    try {
      await start();
      toast(`${label} ajouté aux téléchargements.`, 'ok');
    } catch (err) {
      error = message(err);
    }
  }
  function download(quant: string) {
    const repo = info?.repo;
    if (repo) void queue(quant, () => startDownload(repo, quant, mmproj, store || undefined));
  }
  function downloadFile(kind: DraftFile, file: string) {
    const repo = info?.repo;
    if (repo) void queue(kind === 'mtp' ? 'Brouillon MTP' : 'Brouillon DFlash', () => downloadDraft(repo, kind, file, store || undefined));
  }

  const date = (s: string | null) => (s ? new Date(s).toLocaleDateString('fr-FR') : '');
  const tone: Record<Verdict, Tone> = { fits: 'ok', tight: 'warn', offload: 'warn', no_fit: 'danger', unknown: 'neutral' };
  const mmOptions = $derived([
    { value: '', label: 'sans' },
    ...(info?.mmproj ?? []).map((m) => ({ value: m.name, label: `${m.name} (${octets(m.size)})` })),
  ]);
</script>

<div class="hf">
  <form class="hf-search" onsubmit={search} role="search">
    <Select label="Moteur" value={engine} onchange={e => filter(e.currentTarget.value)}>
      <option value="all">Tous</option>
      <optgroup label="Moteurs EngineX">
        {#each local as item}<option value={item[0]}>{item[1]}</option>{/each}
      </optgroup>
      <optgroup label="Autres moteurs sur Hugging Face">
        {#each external as item}<option value={'hf:' + item[0]}>{item[1]}</option>{/each}
      </optgroup>
      <optgroup label="Bibliothèques et formats">
        {#each libraries as item}<option value={'hf:' + item[0]}>{item[1]}</option>{/each}
      </optgroup>
    </Select>
    <Input label="Modèle" icon={SearchIcon} placeholder="Nom ou lien Hugging Face" bind:value={text} aria-label="Chercher sur Hugging Face" />
    <Button type="submit" variant="primary" {busy}>Chercher</Button>
  </form>
  {#if engine.startsWith('hf:')}
    <p class="muted">Filtre par étiquette Hugging Face. Seuls les modèles compatibles avec un moteur EngineX sont installables ici.</p>
  {:else if engine === 'qengine'}
    <p class="muted">Les modèles marqués « Fiche externe » nécessitent un profil que cette version d’EngineX ne propose pas.</p>
  {/if}
  {#if error}<Note tone="danger">{error}</Note>{/if}
  {#if selected}
    {@const hit = selected}
    <section class="repo" aria-label={hit.repo}>
      <button type="button" class="back" onclick={() => { selected = null; error = ''; }}><Icon icon={ArrowLeft} size={16} />Retour aux résultats</button>
      <h2 class="rname">{hit.repo}</h2>
      <p class="muted"><a href={'https://huggingface.co/' + hit.repo} target="_blank" rel="noreferrer">Fiche sur Hugging Face</a></p>
      {#if hit.kind === 'venus'}
        <p>QEngine · KF4 · 46,16 Go · 65 536 jetons par défaut</p>
        {#if installed(hit.repo)}
          <p>Ce modèle est installé. Chargez-le ou changez ses réglages dans <a href="#presets">Presets</a>.</p>
        {:else if queued}
          <p>Suivre Agent-Venus dans <a href="#models/downloads">Téléchargements</a>.</p>
        {:else}
          <p class="muted">Les poids incluent une table de 20,8 Go en mémoire système. Après installation, lancez « Essayer » dans Presets pour vérifier le texte et les outils sur vos cartes.</p>
          <div class="opts">
            {#if storeOptions.length > 1}<Select label="Emplacement" bind:value={store} options={storeOptions} />{/if}
            <Button icon={Download} variant="primary" busy={installing} onclick={() => installVenus(hit)}>Installer avec QEngine</Button>
          </div>
        {/if}
      {:else}
        {#if installed(hit.repo)}
          <p>Ce modèle est installé. Chargez-le ou changez ses réglages dans <a href="#presets">Presets</a>.</p>
        {:else if hit.repo.includes('NemoChonk')}
          <p>Ces poids s’installent dans les paramètres du moteur. EngineX crée alors un preset QEngine, sans télécharger de GGUF.</p>
        {:else}
          <p>Ce profil QEngine utilise les poids natifs et un preset du modèle GGUF correspondant. Vous pouvez installer les poids dans les paramètres du moteur.</p>
        {/if}
        <div><Button href="#settings/engine">Ouvrir les réglages de QEngine</Button></div>
      {/if}
    </section>
  {:else if info}
    {@const r = info}
    <section class="repo" aria-label={r.repo}>
      <button type="button" class="back" onclick={() => (info = null)}><Icon icon={ArrowLeft} size={16} />Retour aux résultats</button>
      <h2 class="rname">{r.repo}</h2>
      {#if r.base_model}<p class="muted">Modèle de base : {r.base_model}</p>{/if}
      {#if r.gated}<Note tone="warn">Accès restreint : non téléchargeable sans compte.</Note>{/if}

      <div class="opts">
        <Select label="Contexte" bind:value={ctx} onchange={loadFits} options={[
          { value: 32768, label: '32k' }, { value: 65536, label: '64k' }, { value: 131072, label: '128k' },
        ]} />
        <Select label="Cache KV" bind:value={kv} onchange={loadFits} options={[
          { value: 'q8_0', label: 'q8_0' }, { value: 'f16', label: 'f16' }, { value: 'q4_0', label: 'q4_0' },
        ]} />
        {#if storeOptions.length > 1}
          <Select label="Emplacement" bind:value={store} options={storeOptions} />
        {/if}
        {#if r.mmproj.length}
          <Select label="Vision (mmproj)" value={mmproj ?? ''} options={mmOptions}
            onchange={(e) => { mmproj = e.currentTarget.value || null; loadFits(); }} />
        {/if}
      </div>

      <ul class="quants" aria-label="Quantifications">
        {#each r.groups as g (g.quant)}
          {@const f = fits[g.quant]}
          <li>
            <div class="qn">
              <span class="mono">{g.quant}</span>
              <span class="muted num">{octets(g.total_size)}{#if g.files.length > 1}, {g.files.length} tranches{/if}</span>
            </div>
            <div class="qfit">
              {#if f === undefined}<span class="muted">Estimation…</span>
              {:else if typeof f === 'string'}<span class="muted">{f}</span>
              {:else}
                <Badge tone={tone[f.report.verdict]} dot>{VERDICT[f.report.verdict]}</Badge>
                {#if f.report.cards.length}
                  <span class="muted num">
                    {f.report.cards.map((c, i) => `CUDA${i} ${gb(c.need_mib)} / ${gb(c.avail_mib)}`).join(', ')} Go
                  </span>
                {/if}
                {#if f.report.engram_mib}
                  <span class="muted num">+ engram {gb(f.report.engram_mib)} Go sur disque</span>
                {/if}
              {/if}
            </div>
            {#if installed(r.repo, g.files[0].name)}<Badge tone="ok">Installé</Badge>
            {:else}<Button icon={Download} disabled={r.gated} onclick={() => download(g.quant)}>Télécharger</Button>{/if}
          </li>
        {/each}
      </ul>
      {#snippet draftFiles(kind: DraftFile, label: string, files: FileSpec[], text: string)}
        {#if files.length}
          <h3>{label}</h3>
          <p class="muted foot">{text}</p>
          <ul class="quants" aria-label={label}>
            {#each files as file (file.name)}
              <li>
                <span class="mono">{octets(file.size)}</span>
                <span class="draft-name">{file.name}</span>
                {#if installed(r.repo, file.name)}<Badge tone="ok">Installé</Badge>
                {:else}<Button icon={Download} disabled={r.gated} onclick={() => downloadFile(kind, file.name)}>Télécharger</Button>{/if}
              </li>
            {/each}
          </ul>
        {/if}
      {/snippet}
      {@render draftFiles('mtp', 'Brouillons MTP', r.mtp,
        'Facultatif. Après le téléchargement, choisissez le fichier dans le réglage « Brouillon » du preset.')}
      {@render draftFiles('dflash', 'Brouillons DFlash', r.dflash,
        'Facultatif. Accélère seulement le modèle pour lequel il est entraîné. Un seul fichier suffit, le plus petit prend le moins de VRAM. Choisissez-le ensuite dans le réglage « Brouillon » du preset.')}
      <p class="muted foot">
        Estimation prudente ; les modèles à fenêtre glissante (Gemma 3…) sont surestimés.
        Suivre l’avancement dans <a href="#models/downloads">Téléchargements</a>.
      </p>
    </section>
  {:else if hits.length}
    <ul class="hits" aria-label="Résultats">
      {#each hits as h (h.repo)}
        <li>
          {#snippet result()}
            <span class="hname">
              <span class="repo-title">{h.repo}</span>
              {#if h.gated}<Badge tone="warn"><Icon icon={Lock} size={14} />accès restreint</Badge>{/if}
            </span>
            <span class="hmeta num">
              {#if h.kind === 'venus'}QEngine · KF4 · 46,16 Go · {installed(h.repo) ? 'Installé' : 'Installation locale'}
              {:else if h.kind === 'profile'}QEngine · {installed(h.repo) ? 'Installé' : 'Poids natifs dans les paramètres'}
              {:else}{h.kind === 'external' ? 'Fiche externe' : 'GGUF'}{h.arch ? ' · ' + h.arch : ''} · {int(h.downloads)} téléchargements{#if h.updated}, mis à jour le {date(h.updated)}{/if}{/if}
            </span>
            <span class="chev"><Icon icon={ChevronRight} size={18} /></span>
          {/snippet}
          {#if h.kind === 'external'}
            <a class="hit" href={'https://huggingface.co/' + h.repo} target="_blank" rel="noreferrer">{@render result()}</a>
          {:else}
            <button type="button" class="hit" onclick={() => open(h)}>{@render result()}</button>
          {/if}
        </li>
      {/each}
    </ul>
  {:else if busy}
    <p role="status" class="muted">Recherche sur Hugging Face…</p>
  {:else if searched}
    <EmptyState icon={SearchIcon} title="Aucun modèle trouvé" text="Essayez un nom plus court ou sélectionnez Tous dans le filtre Moteur." />
  {:else}
    <EmptyState icon={SearchIcon} title="Chercher un modèle" text="Choisissez un moteur ou saisissez un nom de modèle. Vous pouvez aussi coller le lien de son dépôt Hugging Face." />
  {/if}
</div>

<style>
  .draft-name { overflow-wrap: anywhere; min-width: 0; font-size: var(--fs-sm); }
  .hf { display: flex; flex-direction: column; gap: var(--s4); padding: var(--s6); max-width: 1000px; }
  .hf-search { display: grid; grid-template-columns: minmax(150px, 0.6fr) minmax(0, 1.5fr) auto; gap: var(--s2); align-items: flex-end; }
  .hf-search :global(.f) { min-width: 0; }
  .hf-search :global(select) { width: 100%; }
  .repo-title { overflow-wrap: anywhere; }
  a.hit { text-decoration: none; }
  .muted { color: var(--muted); margin: 0; font-size: var(--fs-sm); }
  .hits, .quants { list-style: none; margin: 0; padding: 0; border-top: 1px solid var(--line); }
  .hits li, .quants li { border-bottom: 1px solid var(--line); }
  .hit {
    white-space: normal;
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 2px var(--s4);
    width: 100%;
    min-height: 0;
    padding: var(--s3) var(--s2);
    border: 0;
    border-radius: 0;
    background: none;
    color: var(--text);
    font: inherit;
    font-weight: 400;
    text-align: left;
    cursor: pointer;
    filter: none;
  }
  .hit:hover { background: var(--raised); }
  .hname { display: flex; align-items: center; gap: var(--s2); min-width: 0; font-weight: 600; }
  .hmeta { grid-column: 1; color: var(--muted); font-size: var(--fs-sm); }
  .chev { grid-column: 2; grid-row: 1 / span 2; align-self: center; color: var(--faint); }
  .repo { display: flex; flex-direction: column; gap: var(--s3); }
  .back {
    display: inline-flex;
    align-items: center;
    gap: var(--s2);
    width: fit-content;
    min-height: 0;
    height: 32px;
    padding: 0;
    border: 0;
    background: none;
    color: var(--muted);
    font: inherit;
    font-size: var(--fs-sm);
    font-weight: 400;
    filter: none;
    cursor: pointer;
  }
  .back:hover { color: var(--text); }
  .rname { margin: 0; font-size: var(--fs-xl); font-weight: 600; overflow-wrap: anywhere; }
  .opts { display: flex; align-items: flex-end; flex-wrap: wrap; gap: var(--s4); }
  .opts > :global(*) { min-width: 140px; }
  .quants li { display: grid; grid-template-columns: 200px minmax(0, 1fr) auto; align-items: center; gap: var(--s4); padding: var(--s3) 0; }
  .qn { display: flex; flex-direction: column; gap: 2px; }
  .qn .mono { font-weight: 600; }
  .qfit { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); min-width: 0; }
  .foot { margin-top: var(--s2); }

  @media (max-width: 767px) {
    .hf { padding: var(--s4); }
    .hf-search { grid-template-columns: minmax(0, 1fr) auto; }
    .hf-search > :global(:first-child) { grid-column: 1 / -1; }
    .hf-search :global(.box) { height: var(--touch); }
    .hf-search :global(.btn) { height: var(--touch); }
    .hit { min-height: 60px; }
    .quants li { grid-template-columns: minmax(0, 1fr) auto; }
    .draft-name, .qfit { grid-column: 1 / -1; grid-row: 2; }
    .quants :global(.btn) { height: var(--touch); }
    .opts :global(.sel) { height: var(--touch); }
  }
</style>
