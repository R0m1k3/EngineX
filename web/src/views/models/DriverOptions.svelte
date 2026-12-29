<script lang="ts">
  import Cpu from '@lucide/svelte/icons/cpu';
  import Layers from '@lucide/svelte/icons/layers';
  import Boxes from '@lucide/svelte/icons/boxes';
  import CircleCheck from '@lucide/svelte/icons/circle-check';
  import { driverName, type Preset, type Driver, type DriverOptions } from '../../lib/api';
  import { Icon, Input, Select, Switch } from '../../lib/ui';
  import Note from '../settings/Note.svelte';

  let { preset, driver = $bindable(), options = $bindable() }: {
    preset: Preset; driver: Driver; options: DriverOptions;
  } = $props();
  const reason = $derived(preset.drivers.find(d => d.name === driver)?.reason);
  const strata = $derived(options.strata);
  const ik = $derived(options['ik_llama.cpp']);
  const cache = ['auto', 'f16', 'q8_0', 'q4_0'].map(value => ({ value, label: value === 'auto' ? 'Automatique' : value }));
  const num = (v: string) => v === '' ? null : Number(v);
</script>

<h3>Moteur de ce preset</h3>
<div class="drivers">
  {#each preset.drivers.filter(d => d.name !== 'maxwell' || !d.reason || driver === 'maxwell') as d (d.name)}
    <button type="button" aria-pressed={driver === d.name} onclick={() => driver = d.name}>
      <Icon icon={d.name === 'strata' ? Layers : d.name === 'ik_llama.cpp' ? Boxes : Cpu} size={20} />
      <span>{driverName(d.name)}<small>{d.reason ? (d.name === 'llama.cpp' || d.name === 'maxwell' ? 'Incompatible' : 'À valider') : 'Compatible'}</small></span>
      {#if driver === d.name}<CircleCheck size={16} />{/if}
    </button>
  {/each}
</div>
{#if reason}
  <Note tone="warn">{reason} Vous pouvez enregistrer ses réglages.</Note>
{:else}
  <p>Chaque moteur conserve ses réglages. Le modèle reste sur le même disque.</p>
{/if}
{#if driver === 'strata'}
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
  small { display: block; margin-top: 2px; }
  .drivers, .fields { display: grid; grid-template-columns: repeat(auto-fit,minmax(min(150px,100%),1fr)); gap: 10px; margin-bottom: 10px; }
  .fields { grid-template-columns: repeat(2, minmax(0,1fr)); gap: 16px; margin-top: 16px; }
  button { display: flex; justify-content: flex-start; align-items: center; gap: 8px; padding: 10px; text-align: left; background: transparent; color: var(--text); border: 1px solid var(--line-strong); border-radius: 7px; min-height: 64px; }
  span { flex: 1; font-weight: 600; }
  button:hover, button[aria-pressed=true] { border-color: var(--accent); color: var(--accent); background: color-mix(in srgb,var(--accent) 10%, transparent); }
  @media(max-width: 767px) {
    .drivers, .fields { grid-template-columns: 1fr; }
    button { min-height: 46px; }
    small { display: inline; margin-left: 10px; }
  }
</style>
