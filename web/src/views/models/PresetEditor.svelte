<script lang="ts">
  import { gb, int, octets } from '../../lib/ui/format';
  import type { Snippet } from 'svelte';
  import Save from '@lucide/svelte/icons/save';
  import Sampling from './Sampling.svelte';
  import Button from '../../lib/ui/Button.svelte';
  import Input from '../../lib/ui/Input.svelte';
  import Select from '../../lib/ui/Select.svelte';
  import Switch from '../../lib/ui/Switch.svelte';
  import Segmented from '../../lib/ui/Segmented.svelte';
  import Gauge from '../../lib/ui/Gauge.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import DriverOptions from './DriverOptions.svelte';
  import Tabs from '../../lib/ui/Tabs.svelte';
  import Pencil from '@lucide/svelte/icons/pencil';
  import { untrack } from 'svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import type { GaugeRow, Tone } from '../../lib/ui/types';
  import Section from '../settings/Section.svelte';
  import Note from '../settings/Note.svelte';
  import {
    harnessOptions, savePreset, presetFit, message, engine, hasMtp, isDflash, ApiError, VERDICT,
    type Preset, type PresetDraft, type LocalModel, type PresetSettings, type EngineInfo,
    type FitReport, type Gpu, type Verdict,
  } from '../../lib/api';

  let { preset, model, models = [], saved, actions, tools, previous, changed }: {
    preset: Preset; model: LocalModel | undefined; models?: LocalModel[]; saved: () => Promise<void>; actions: Snippet<[boolean]>; tools: Snippet<[boolean]>; previous?: PresetDraft; changed: (value: PresetDraft | undefined) => void;
  } = $props();

  const restored = untrack(() => $state.snapshot(previous));
  const base = untrack(() => restored?.base ?? $state.snapshot(preset));
  let options = $state(restored?.options ?? structuredClone(base.driver_options));
  let harness = $state(restored?.harness ?? base.bench_harness);
  let driver = $state(restored?.driver ?? base.engine);
  let tab = $state('motor');
  let rename = $state(false);
  const native = $derived(driver === 'llama.cpp' || driver === 'maxwell');
  const draft = () => JSON.stringify([name,s,options,driver,harness,extra,split]);
  let name = $state(restored?.name ?? base.name);
  let s = $state<PresetSettings>(restored?.settings ?? structuredClone(base.settings));
  let split = $state(restored?.split ?? base.settings.tensor_split?.join(',') ?? '');
  let extra = $state(restored?.extra ?? base.settings.extra_args.join(' '));
  const original = JSON.stringify([base.name,base.settings,base.driver_options,base.engine,base.bench_harness,base.settings.extra_args.join(' '),base.settings.tensor_split?.join(',') ?? '']);
  const dirty = $derived(draft() !== original);
  $effect(() => {
    const current = dirty ? $state.snapshot({base, name, settings:s, options, driver, harness, extra, split}) : undefined;
    untrack(() => changed(current));
  });
  let error = $state('');
  let busy = $state(false);
  let caps = $state<EngineInfo['caps']>(null);
  let gpus = $state<Gpu[]>([]);
  let ram = $state<number | null>(null);
  let measured = $state<number | null>(null);
  engine().then((e) => {
    caps = e.loaded?.engine === base.engine ? e.caps : null;
    gpus = e.gpus;
    ram = e.ram_available_mib;
    measured = e.measured_at;
  }).catch(() => {});

  const mtpOk = $derived(hasMtp(model?.meta));
  const externalMtp = $derived(models.filter((m) =>
    m.mtp_file && m.repo === model?.repo && m.meta.arch === model.meta.arch &&
    m.meta.embedding_length === model.meta.embedding_length && hasMtp(m.meta) &&
    (m.meta.block_count ?? 0) - (m.meta.nextn_predict_layers ?? 0) === model.meta.block_count,
  ));
  const isMoe = $derived(!!model?.meta.expert_count);
  // Brouillon possible : un autre modèle local, plus petit, de la même architecture.
  const drafts = $derived(
    models.filter((m) => !m.mtp_file && m.file.toLowerCase().endsWith('.gguf') && m.id !== model?.id && m.size_bytes < (model?.size_bytes ?? 0) && m.meta.arch === model?.meta.arch),
  );
  // Brouillon DFlash : entraîné pour un seul modèle, parfois publié dans un autre dépôt.
  const same = (a: unknown, b: unknown) => a == null || b == null || a === b;
  const dflash = $derived(isDflash(model?.meta) ? [] : models.filter((m) =>
    isDflash(m.meta) && same(m.meta.vocab_size, model?.meta.vocab_size) && same(m.meta.embedding_length, model?.meta.embedding_length),
  ));
  const dflashPicked = $derived(s.spec.draft === 'model' && dflash.some((m) => m.id === s.spec.draft_model_id));
  const optNum = (v: string) => (v.trim() === '' ? null : Number(v));

  function setDraft(v: string) {
    if (v === 'mtp' || v === 'none') {
      s.spec.draft = v;
      s.spec.draft_model_id = null;
    } else {
      s.spec.draft = externalMtp.some((m) => String(m.id) === v) ? 'mtp' : 'model';
      s.spec.draft_model_id = Number(v);
    }
  }
  const draftValue = $derived(s.spec.draft !== 'none' && s.spec.draft_model_id != null ? String(s.spec.draft_model_id) : s.spec.draft);
  const draftOptions = $derived([
    { value: 'none', label: 'Aucun' },
    { value: 'mtp', label: mtpOk ? 'MTP du modèle' : 'MTP du modèle (absent de ce GGUF)', disabled: !mtpOk },
    ...externalMtp.map((m) => ({
      value: String(m.id), label: `MTP externe · ${m.file.split('/').pop()} (${octets(m.size_bytes)})`,
      disabled: m.moving || !m.available,
    })),
    ...dflash.map((m) => ({
      value: String(m.id), label: `DFlash · ${m.file.split('/').pop()} (${octets(m.size_bytes)})`,
      disabled: m.moving || !m.available,
    })),
    ...drafts.map((d) => ({ value: String(d.id), label: `${d.repo.split('/').pop()} (${d.file.split('/').pop()})` })),
  ]);

  // Place estimée avec les réglages en cours d'édition.
  let fit = $state<FitReport | null>(null);
  const extraArgs = $derived(extra.trim() ? extra.trim().split(/\s+/) : []);
  $effect(() => {
    const selected = driver;
    if (!native) { fit = null; return; }
    const settings = $state.snapshot(s);
    settings.tensor_split = split.trim() ? split.split(',').map(Number) : null;
    settings.extra_args = [...extraArgs];
    const id = preset.id;
    let current = true;
    const timer = setTimeout(() => {
      presetFit(id, settings, selected)
        .then((report) => { if (current) fit = report; })
        .catch(() => { if (current) fit = null; });
    }, 400);
    return () => { current = false; clearTimeout(timer); };
  });

  // Jauge : une ligne par carte (besoin estimé sur place disponible) et une pour le processeur.
  // L'estimation donne le cache KV en total : il est réparti entre les cartes au prorata
  // de leur besoin (les couches, donc leur cache, suivent --fit). Sans flash attention,
  // la matrice d'attention réservée par carte forme le segment « calcul ».
  const rows = $derived.by<GaugeRow[]>(() => {
    if (!fit) return [];
    const f = fit;
    const need = f.cards.reduce((a, c) => a + c.need_mib, 0);
    const out: GaugeRow[] = f.cards.map((c, i) => {
      const g = gpus[c.device];
      const kv = need > 0 ? Math.min(c.need_mib, (f.kv_mib * c.need_mib) / need) : 0;
      const extra = (s.flash_attn ? 0 : f.no_fa_mib) + (i === 0 ? (f.mask_mib ?? 0) : 0);
      const compute = Math.min(extra, Math.max(0, c.need_mib - kv));
      return {
        label: `CUDA${c.device}`,
        sub: g?.name,
        total_mib: c.avail_mib,
        weights_mib: Math.max(0, c.need_mib - kv - compute),
        kv_mib: kv,
        compute_mib: compute || undefined,
      };
    });
    out.push({
      label: 'CPU',
      sub: 'RAM système',
      total_mib: 0,
      note: f.cpu_mib > 0 ? `${gb(f.cpu_mib)} Go` : 'rien',
    });
    if (f.engram_mib) {
      out.push({ label: 'Disque', sub: 'table engram', total_mib: 0, note: `${gb(f.engram_mib)} Go, lue à la demande` });
    }
    return out;
  });
  // Seuil de compactage de Codex (miroir de `codex_config::compact_limit`) : contexte
  // par requête, moins la réflexion (16 384 si elle est illimitée) et 10 240 de marge,
  // entre 50 % et 75 % du contexte.
  const compactAt = $derived.by(() => {
    const ctx = Math.floor((s.ctx || 0) / Math.max(1, s.parallel || 1));
    const reserve = (s.reasoning === 'on' ? (s.reasoning_budget ?? 16384) : 0) + 10240;
    return Math.max(Math.min(Math.round(ctx * 0.75), Math.max(0, ctx - reserve)), Math.floor(ctx / 2));
  });
  const verdictTone: Record<Verdict, Tone> = { fits: 'ok', tight: 'warn', offload: 'warn', no_fit: 'danger', unknown: 'neutral' };

  async function save() {
    error = '';
    const ts = split.trim() ? split.split(',').map((x) => Number(x.trim())) : null;
    if (ts && ts.some((x) => !Number.isFinite(x) || x < 0)) {
      error = 'Répartition : nombres positifs séparés par des virgules (ex. 16,12).';
      return;
    }
    const settings: PresetSettings = {
      ...$state.snapshot(s),
      tensor_split: ts,
      extra_args: [...extraArgs],
    };
    busy = true;
    try {
      const r = await savePreset(preset.id, name, settings, driver, base.revision, $state.snapshot(options), harness);
      toast(r.reload_needed ? 'Enregistré. Rechargez le preset pour appliquer ces réglages.' : 'Preset enregistré.', 'ok');
      await saved();
    } catch (e) {
      error = e instanceof ApiError && e.code === 'changed_since'
        ? 'Une autre fenêtre a modifié le preset. Votre brouillon est conservé.' : message(e);
    } finally {
      busy = false;
    }
  }
</script>

<div class="pe">
  <header class="top">
    <div class="ttl">
      {#if rename}<Input label="Nom du preset" bind:value={name} maxlength={120} />
      {:else}<h2><span class="ell">{name || preset.name}</span><Button variant="ghost" icon={Pencil} label="Renommer" onclick={() => rename = true}/></h2>{/if}
      {#if model}
        <p class="sub">
          {model.repo}, {model.file.split('/').pop()}{model.shards.length > 1 ? ` (${model.shards.length} tranches)` : ''}
          ({octets(model.size_bytes)}){#if model.mmproj} et {model.mmproj.split('/').pop()}{/if}
        </p>
      {:else}
        <p class="sub">Modèle introuvable.</p>
      {/if}
    </div>
    <div class="acts">
      {@render tools(dirty || busy)}
    </div>
  </header>
  {#if preset.reload_needed}
    <Note tone="warn">En service avec {preset.loaded_engine}, révision {preset.loaded_revision}. La révision {preset.revision} attend son chargement.</Note>
  {/if}
  {#if preset.revision !== base.revision}
    <Note tone="warn">Le preset a changé dans une autre fenêtre. Vos modifications restent ici. Annulez-les pour relire la version enregistrée.</Note>
  {/if}
  <Tabs label="Réglages du preset" bind:active={tab} items={driver === 'qengine' ? [{id:'motor',label:'Moteur'}] : [{id:'motor',label:'Moteur'},{id:'responses',label:'Réponses'}, {id:'advanced',label:'Avancé'}]}/>
  {#if tab === 'motor'}
    <DriverOptions {preset} arch={model?.meta.arch} {dirty} bind:driver bind:options />
    {#if driver !== 'qengine'}
    {#if native}
      <Section title="Exercices de code" text="Ce choix s’applique au Tester. Pour les conversations, ouvrez Paramètres → Sessions.">
        <Select label="Harnais par défaut" bind:value={harness} options={harnessOptions} />
      </Section>
    {/if}
  <Section title="Contexte" text="QEngine utilise son propre contexte de test.">
    <div class="g4">
      <Input label="Contexte" unit="jetons" type="number" min="512" max={model?.meta.context_length ?? 1048576} step="1024"
        bind:value={s.ctx} hint={model?.meta.context_length ? `${int(model.meta.context_length)} au maximum` : undefined} />
      {#if native}<Select label="Cache KV" bind:value={s.kv_type} options={[
        { value: 'q8_0', label: 'q8_0' }, { value: 'f16', label: 'f16' }, { value: 'q4_0', label: 'q4_0' },
      ]} hint={model?.meta.arch === 'maxwell-moe' ? 'f16 : bien plus rapide sur un long contexte, deux fois plus de place' : undefined} />
      {/if}<Input label="Requêtes en parallèle" type="number" min="1" max="8" bind:value={s.parallel} />
    </div>
    {#if native}<div class="switches">
      <Switch bind:checked={s.flash_attn}>Flash attention</Switch>
      {#if model?.mmproj}<Switch bind:checked={s.mmproj}>Vision (mmproj chargé)</Switch>{/if}
    </div>{/if}
  </Section>
    {/if}

    {#if native}
  <Section title="Place en mémoire" text="Estimation pour les réglages en cours. --fit répartit les couches sur les cartes.">
    {#snippet aside()}
      {#if fit && fit.verdict !== 'unknown'}
        <div class="verdict"><Badge tone={verdictTone[fit.verdict]} dot>{VERDICT[fit.verdict]}</Badge></div>
      {/if}
    {/snippet}
    {#if fit && fit.verdict !== 'unknown'}
      <Gauge {rows} size="lg" legend />
      {#if fit.cpu_mib > 0}
        <Note tone="danger">
          Environ {gb(fit.cpu_mib)} Go à placer en RAM.
          {#if ram != null && fit.cpu_mib > ram}
            Il manque environ {gb(fit.cpu_mib - ram)} Go pour tout garder en mémoire. Les lectures sur disque peuvent ralentir fortement la génération.
          {:else}
            Le processeur prendra en charge une partie du calcul.
          {/if}
        </Note>
      {/if}
    {:else if fit}
      <p class="muted">Estimation impossible pour ce modèle.</p>
    {:else}
      <p class="muted">Estimation en cours…</p>
    {/if}
    {#if ram != null || measured}
      <p class="hint">
        {#if ram != null}RAM disponible à l’ouverture du preset : {gb(ram)} Go.{/if}
        {#if measured}Occupation des cartes hors moteur relevée le {new Date(measured * 1000).toLocaleString('fr-FR')}.{/if}
      </p>
    {/if}
    {#if fit?.mask_mib}
      <Note tone="warn">
        Inkling 2 : llama.cpp réserve sur CUDA0 un masque d’attention d’environ {gb(fit.mask_mib)} Go,
        proportionnel au lot physique (-ub) × contexte. Baissez le lot physique (256 ou 512) ou le contexte.
      </Note>
    {/if}
    {#if !s.flash_attn}
      <Note tone="warn">
        Sans flash attention, llama.cpp réserve la matrice d’attention entière sur chaque carte
        {#if fit?.no_fa_mib}(≈ {gb(fit.no_fa_mib)} Go de plus par carte à ce contexte){/if}.
        {#if s.kv_type !== 'f16'}Et un cache quantifié ({s.kv_type}) demande la flash attention.{/if}
      </Note>
    {/if}
  </Section>

    {/if}
  {:else if tab === 'responses'}
  <Sampling {preset} bind:s />
  <Section title="Réflexion" text="Bornes par réponse, pour qu’une réflexion ne remplisse pas tout le contexte.">
    <div class="field">
      <span class="lab">Raisonnement</span>
      <Segmented label="Raisonnement" bind:value={s.reasoning} options={[{ value: 'on', label: 'Activé' }, { value: 'off', label: 'Désactivé' }]} />
    </div>
    <div class="g2">
      {#if s.reasoning === 'on'}
        <Input label="Réflexion max par réponse" unit="jetons" type="number" min="256" step="1024" placeholder="illimitée"
          hint="Au-delà, le modèle passe à la réponse. Vide = illimitée."
          value={s.reasoning_budget ?? ''} oninput={(e) => (s.reasoning_budget = optNum(e.currentTarget.value))} />
      {/if}
      <Input label="Sortie max par réponse" unit="jetons" type="number" min="256" step="1024" placeholder="illimitée"
        hint="Réflexion comprise. Vide = jusqu’à la fin du contexte."
        value={s.max_output ?? ''} oninput={(e) => (s.max_output = optNum(e.currentTarget.value))} />
    </div>
    {#if compactAt > 0 && compactAt < 20480}
      <Note tone="warn">
        Le contexte sera résumé dès {int(compactAt)} jetons. Après un résumé, il en reste déjà environ 7 000
        (consignes et résumé) : le modèle risque de résumer en boucle sans avancer. Augmentez le contexte
        ou baissez la réflexion max.
      </Note>
    {/if}
  </Section>

  {:else if native}
  <Section title="Accélération" text="Décodage spéculatif, experts et taille des lots. Rechargement nécessaire.">
    {#if caps && !caps.spec}<Note tone="warn">Ce llama-server n’a pas le décodage spéculatif (MTP, brouillon) : options ignorées.</Note>{/if}
    {#if dflashPicked && caps && caps.spec && !caps.dflash}<Note tone="warn">Ce llama-server ne connaît pas encore DFlash : le modèle démarre sans ce brouillon. Mettez le moteur à jour.</Note>{/if}
    <div class="g2">
      <Select label="Brouillon (décodage spéculatif)" value={draftValue} options={draftOptions}
        onchange={(e) => setDraft(e.currentTarget.value)} />
      {#if s.spec.draft !== 'none'}
        <Input label="Jetons proposés par étape" type="number" min="1" max="16" bind:value={s.spec.draft_max} />
      {/if}
    </div>
    <div class="switches">
      <Switch bind:checked={s.spec.ngram}>Brouillon ngram (répétitions du contexte, sans VRAM)</Switch>
    </div>
    {#if isMoe}
      <div class="g2">
        <Select label="Experts MoE ({model?.meta.expert_count} experts, {model?.meta.expert_used_count ?? '?'} actifs)" bind:value={s.moe.mode} options={[
          { value: 'auto', label: 'automatique (--fit)' },
          { value: 'all_cpu', label: 'tous en RAM' },
          { value: 'layers', label: 'N premières couches en RAM' },
        ]} />
        {#if s.moe.mode === 'layers'}
          <Input label="Couches d’experts en RAM" type="number" min="1" max={model?.meta.block_count ?? 1024} bind:value={s.moe.cpu_layers} />
        {/if}
        {#if s.moe.mode !== 'auto'}
          <Input label="Cache GPU des experts" unit="Mio" hint="0 = sans" type="number" min="0" max="65536" step="512" bind:value={s.moe.cache_mib} />
        {/if}
      </div>
    {/if}
    <div class="g2">
      <Input label="Lot logique -b" placeholder="2048" hint="Vide = 2048" type="number" min="32" max="16384" step="512"
        value={s.batch ?? ''} oninput={(e) => (s.batch = optNum(e.currentTarget.value))} />
      <Input label="Lot physique -ub" placeholder="512" hint="Vide = 512" type="number" min="32" max="16384" step="256"
        value={s.ubatch ?? ''} oninput={(e) => (s.ubatch = optNum(e.currentTarget.value))} />
    </div>
    {#if s.spec.ngram && s.moe.mode !== 'auto'}
      <p class="hint">ngram est retiré au lancement tant que des experts sont en RAM : la vérification passerait par le CPU.</p>
    {/if}
    {#if dflashPicked}
      <p class="hint">Un DFlash ne va qu’avec le modèle pour lequel il est entraîné. Essayez 4 à 7 jetons par étape et comparez la vitesse avec et sans.</p>
    {/if}
    {#if s.spec.draft !== 'none'}
      <p class="hint">Si le brouillon empêche le chargement, le modèle est relancé sans et la barre du moteur le signale.</p>
    {/if}
  </Section>

  <Section title="Avancé" text="Placement sur les cartes et options passées telles quelles à llama-server.">
    <div class="g2">

      <Input label="Marge VRAM par carte" unit="Mio" type="number" min="0" max="16384" step="256" bind:value={s.fit_target_mib} />
      <Input label="Répartition manuelle" placeholder="ex. 16,12" hint="Vide = automatique (--fit)" bind:value={split} />
      <Input label="Options llama-server en plus" class="mono-in" placeholder="ex. --no-mmap" bind:value={extra} />
    </div>
  </Section>
  {:else}
    <p>Les options de ce moteur sont dans l’onglet Moteur. Les réglages de llama.cpp restent enregistrés séparément.</p>
  {/if}
  <div class="bottom">
    {#if error}<Note tone="danger">{error}</Note>{/if}
    <div class="acts">
      {#if dirty}
        <Button variant="ghost" disabled={busy} onclick={saved}>Annuler les modifications</Button>
        <Button variant="primary" icon={Save} onclick={save} {busy} disabled={!name.trim() || preset.revision !== base.revision}>Enregistrer</Button>
      {:else}
        {@render actions(busy)}
      {/if}
    </div>
  </div>

</div>

<style>
  .bottom { position: sticky; bottom: 0; padding: 16px 0; background: var(--bg); border-top: 1px solid var(--line); z-index: 1; }
  .pe :global(.sec) { padding: 20px 0; grid-template-columns: minmax(0,1fr); gap: 12px; }
  .pe :global(.sec:last-of-type) { border-bottom: none; }
  .pe { padding-inline: clamp(16px,2vw,28px); display: flex; flex-direction: column; min-width: 0; }
  .top {

    display: flex;
    align-items: flex-start;
    gap: var(--s4);
    padding: 22px 0 16px;
    background: var(--bg);

  }
  .ttl { flex: 1; min-width: 0; }
  h2 { display: flex; align-items: center; gap: 6px; margin: 0; font-size: var(--fs-xl); font-weight: 600; line-height: 1.3; }
  .sub { margin: var(--s1) 0 0; color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .acts { display: flex; gap: var(--s2); align-items: center; flex-wrap: wrap; justify-content: flex-end; }

  .verdict { margin-top: var(--s3); }
  .muted { color: var(--muted); margin: 0; }
  .hint { margin: 0; color: var(--muted); font-size: var(--fs-sm); }
  .g4 { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: var(--s4); }
  .g2 { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--s4); }
  .switches { display: flex; flex-wrap: wrap; gap: var(--s2) var(--s6); }
  .field { display: flex; flex-direction: column; gap: var(--s2); }
  .lab { color: var(--muted); font-size: var(--fs-sm); }
  .g2 :global(.mono-in input) { font-family: var(--mono); }
  @media (max-width: 1279px) {
    .g4 { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  }
  @media (max-width: 767px) {
    .top { position: static; flex-direction: column; padding: 16px 0 8px; gap: 8px; }
    .ttl { width: 100%; }
    .acts { justify-content: flex-start; width: 100%; }
    .acts :global(.btn) { height: var(--touch); min-width: var(--touch); }
    .bottom .acts {justify-content: space-between;}

    .g4, .g2 { grid-template-columns: minmax(0, 1fr); }
    .switches :global(.sw) { height: var(--touch); }
    .pe :global(.box), .pe :global(.sel) { height: var(--touch); }
  }
</style>
