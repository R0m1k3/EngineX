<script lang="ts">
  import CircuitBoard from '@lucide/svelte/icons/circuit-board';
  import Cpu from '@lucide/svelte/icons/cpu';
  import Layers from '@lucide/svelte/icons/layers';
  import Boxes from '@lucide/svelte/icons/boxes';
  import CircleCheck from '@lucide/svelte/icons/circle-check';
  import { driverName, type Preset, type Driver, type DriverOptions } from '../../lib/api';
  import { Icon, Input, Select, Switch } from '../../lib/ui';
  import Note from '../settings/Note.svelte';

  let { preset, arch, dirty, driver = $bindable(), options = $bindable() }: {
    preset: Preset; arch?: string; dirty: boolean; driver: Driver; options: DriverOptions;
  } = $props();
  const qe = $derived(options.qengine);
  const contexts = [32768, 65536, 131072];
  // Lignes de chaque expert, sur 4 096, gardées par la carte principale.
  const shares = [
    { value: 0, label: 'La moitié de chaque expert' },
    { value: 2560, label: '62,5 %, si elle est la plus grande' },
    { value: 2688, label: '65,6 %, si la seconde attend encore' },
  ];
  let explain = $state('');
  const protectedPreset = $derived(preset.active || preset.default || !!preset.loaded_engine);
  function choose(name: Driver) {
    const reason = preset.drivers.find(d => d.name === name)?.reason;
    explain = '';
    if (reason && (name === 'llama.cpp' || name === 'maxwell' || (name === 'qengine' && !preset.qengine_supported))) {
      explain = reason;
    } else if (reason && protectedPreset) {
      explain = `Dupliquez ce preset pour préparer les réglages de ${driverName(name)}. Ce moteur ne peut pas encore charger le modèle en session.`;
    } else {
      // Premier passage à QEngine : garder le contexte du preset, pas les 32 768 d’origine.
      if (name === 'qengine' && driver !== 'qengine' && preset.engine !== 'qengine') {
        qe.ctx = contexts.filter(n => n <= preset.settings.ctx).pop() ?? contexts[0];
      }
      driver = name;
    }
  }
  const reason = $derived(preset.drivers.find(d => d.name === driver)?.reason);
  const strata = $derived(options.strata);
  const ik = $derived(options['ik_llama.cpp']);
  const cache = ['auto', 'f16', 'q8_0', 'q4_0'].map(value => ({ value, label: value === 'auto' ? 'Automatique' : value }));
  const num = (v: string) => v === '' ? null : Number(v);
</script>

<h3>Moteur de ce preset</h3>
<div class="drivers">
  {#each preset.drivers.filter(d => preset.qengine_only ? d.name === 'qengine' : d.name !== 'maxwell' || !d.reason || driver === 'maxwell') as d (d.name)}
    <button type="button" aria-pressed={driver === d.name} onclick={() => choose(d.name)}>
      <Icon icon={d.name === 'qengine' ? CircuitBoard : d.name === 'strata' ? Layers : d.name === 'ik_llama.cpp' ? Boxes : Cpu} size={20} />
      <span>{driverName(d.name)}<small>{preset.loaded_engine === d.name ? 'En service' : d.name === 'qengine' && !preset.qengine_supported ? 'Incompatible' : d.reason ? (d.name === 'llama.cpp' || d.name === 'maxwell' ? 'Incompatible' : 'À valider') : 'Compatible'}</small></span>
      {#if driver === d.name}<CircleCheck size={16} />{/if}
    </button>
  {/each}
</div>
{#if explain}
  <Note tone="warn">{explain}</Note>
{:else if reason}
  <Note tone="warn">{reason}{driver === 'qengine' ? '' : ' Vous pouvez enregistrer ses réglages.'}</Note>
{:else}
  <p>Chaque moteur conserve ses réglages. Le modèle reste sur le même disque.</p>
{/if}
{#if driver === 'qengine'}
  <div class="fields">
    <Input label="Carte principale" type="number" min="0" max="255" bind:value={qe.primary} />
    <Input label="Seconde carte" type="number" min="0" max="255" placeholder="Aucune" value={qe.secondary ?? ''}
      oninput={e => { qe.secondary = num(e.currentTarget.value); if (qe.secondary == null) qe.share = undefined; }} />
    <Select label="Contexte" bind:value={qe.ctx} options={contexts.map(value => ({value, label: value.toLocaleString('fr-FR') + ' jetons'}))} />
    <Input label="Marge par carte" unit="Mio" type="number" min="256" max="4096" placeholder="Auto" value={qe.margin_mib ?? ''} oninput={e => qe.margin_mib = num(e.currentTarget.value) ?? undefined} />
    {#if arch === 'nemochonk' && qe.secondary != null}
      <Select label="Part de la carte principale" value={qe.share ?? 0} options={shares} onchange={e => qe.share = Number(e.currentTarget.value) || undefined} />
    {/if}
    {#if arch === 'nemochonk'}
      <Switch bind:checked={qe.original}>Projections en BF16</Switch>
    {:else}
      <Switch bind:checked={qe.kv4}>Cache KV sur 4 bits</Switch>
    {/if}
    {#if preset.qengine_only || arch === 'qwen35' || arch === 'nemochonk'}
      <Switch checked={!!qe.mtp} onchange={v => qe.mtp = v || undefined}>Brouillon MTP du modèle</Switch>
    {/if}
  </div>
  {#if preset.qengine_only && arch === 'nemochonk'}
    <p>QEngine lit directement les poids d’origine de NemoChonk. Pour les charger plus vite, placez-les sur le disque le plus rapide dans <a href="#models/local">Modèles → Locaux</a>.</p>
  {:else if preset.qengine_only}
    <p>Agent-Venus utilise directement les poids KF4. Au premier chargement, EngineX vérifie le texte et les outils.</p>
  {:else if arch === 'qwen35'}
    <p>QEngine utilise les poids INT4 de Qwen3.8-27B. Installez-les dans Paramètres → Moteur puis chargez le preset. Votre GGUF reste en place.</p>
  {:else}
  <p>QEngine utilise des poids distincts du GGUF. Le script ci-dessous permet aussi un essai sur une autre machine.</p>
  {#if dirty}
    <p>Enregistrez le preset pour télécharger le script du banc.</p>
  {:else}
    <p><a href={`/api/presets/${preset.id}/qengine/${preset.revision}`} download>Télécharger le script du banc QEngine</a></p>
  {/if}
  {/if}
{:else if driver === 'strata'}
  <div class="fields">
    <Input label="Carte principale" type="number" min="0" max="255" bind:value={strata.primary} />
    <Input label="Seconde carte" type="number" min="0" max="255" placeholder="Aucune" value={strata.peer ?? ''}
      oninput={e => { strata.peer = num(e.currentTarget.value); if (strata.peer == null) strata.peer_pool = false; }} />
    <Input label="Mémoire principale" unit="Mio" type="number" min="0" placeholder="Auto" value={strata.primary_mib ?? ''} oninput={e => strata.primary_mib = num(e.currentTarget.value)} />
    {#if strata.peer != null}
      <Input label="Mémoire de la seconde carte" unit="Mio" type="number" min="0" placeholder="Auto" value={strata.peer_mib ?? ''} oninput={e => strata.peer_mib = num(e.currentTarget.value)} />
      <Switch bind:checked={strata.peer_pool}>Partager la mémoire des cartes</Switch>
    {/if}
    <Input label="RAM" unit="Mio" type="number" min="0" placeholder="Auto" value={strata.ram_mib ?? ''} oninput={e => strata.ram_mib = num(e.currentTarget.value)} />
    <Select label="Format du cache" options={cache} bind:value={strata.cache} />
    <Switch bind:checked={strata.auto_fit}>Ajuster à la mémoire disponible</Switch>
  </div>
{:else if driver === 'ik_llama.cpp'}
  <div class="fields">
    <Input label="Carte principale" type="number" min="0" max="255" bind:value={ik.primary} />
    <Input label="Seconde carte" type="number" placeholder="Aucune" min="0" max="255" value={ik.secondary ?? ''}
      oninput={e => { ik.secondary = num(e.currentTarget.value); if (ik.secondary == null) ik.split_percent = null; }} />
    {#if ik.secondary != null}
      <Input label="Part de la première carte" type="number" unit="%" min="1" max="99" placeholder="Auto" value={ik.split_percent ?? ''} oninput={e => ik.split_percent = num(e.currentTarget.value)} />
    {/if}
    <Input label="Marge par carte" unit="Mio" type="number" min="0" placeholder="Auto" value={ik.margin_mib ?? ''} oninput={e => ik.margin_mib = num(e.currentTarget.value)} />
    <Select label="Format du cache" options={cache} bind:value={ik.cache} />
    <Input label="Lot logique" type="number" min="1" placeholder="Auto" value={ik.batch ?? ''} oninput={e => ik.batch = num(e.currentTarget.value)} />
    <Input label="Lot physique" type="number" min="1" placeholder="Auto" value={ik.ubatch ?? ''} oninput={e => ik.ubatch = num(e.currentTarget.value)} />
  </div>
{/if}

<style>
  h3 { margin: 20px 0 12px; font-size: 16px; }
  p, small { color: var(--muted); font-size: var(--fs-sm); font-weight: 400; }
  p { margin: 8px 0 0; }
  p:last-of-type { margin-bottom: 16px; }
  small { display: block; margin-top: 2px; }
  .drivers, .fields { display: grid; grid-template-columns: repeat(auto-fit,minmax(min(150px,100%),1fr)); gap: 10px; margin-bottom: 10px; }
  .fields { grid-template-columns: repeat(2, minmax(0,1fr)); gap: 16px; margin-top: 16px; }
  .fields :global(.sw) { justify-content: flex-start; align-self: end; }
  button { display: flex; justify-content: flex-start; align-items: center; gap: 8px; padding: 10px; text-align: left; background: transparent; color: var(--text); border: 1px solid var(--line-strong); border-radius: 7px; min-height: 64px; }
  span { overflow-wrap: anywhere; min-width: 0; flex: 1; font-weight: 600; }
  button:hover, button[aria-pressed=true] { border-color: var(--accent); color: var(--accent); background: color-mix(in srgb,var(--accent) 10%, transparent); }
  @media(max-width: 767px) {
    .drivers, .fields { grid-template-columns: 1fr; }
    button { min-height: 46px; }
    small { display: inline; margin-left: 10px; }
  }
</style>
