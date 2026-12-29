<script lang="ts">
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import { Icon, Input } from '../../lib/ui';
  import Section from '../settings/Section.svelte';
  import Note from '../settings/Note.svelte';
  import { SAMPLING, type PresetSettings, type Preset, type SamplingKey, type CandidateSet } from '../../lib/api';
  let { preset, s = $bindable() }: { preset: Preset; s: PresetSettings } = $props();

  const sourceLabel: Record<string, string> = {
    card_repo: 'page HF du dépôt',
    card_base: 'page HF du modèle de base',
    generation_config: 'generation_config.json',
    gguf: 'métadonnées du GGUF',
    defaut: 'non trouvé (défaut de llama.cpp)',
  };
  const labelName: Record<string, string> = { thinking: 'raisonnement', non_thinking: 'sans raisonnement', general: 'général' };

  function setSampling(k: SamplingKey, v: string) {
    s.sampling[k] = v.trim() === '' ? null : Number(v);
  }

  function choose(k: SamplingKey, c: CandidateSet) {
    s.sampling[k] = c.values[k] ?? null;
  }

</script>

  <Section title="Échantillonnage" text="Envoyé avec chaque requête, sans recharger. Valeurs prises sur la page du modèle.">
    {#if preset.sources.error}<Note tone="danger">Sources non lues : {preset.sources.error}</Note>{/if}
    <div class="samp">
      {#each SAMPLING as k (k)}
        {@const o = preset.sources.origins[k]}
        {@const options = preset.sources.to_choose[k]}
        <div class="sk">
          <Input label={k} class="mono-in" value={s.sampling[k] ?? ''} oninput={(e) => setSampling(k, e.currentTarget.value)} placeholder="défaut" inputmode="decimal" />
          <div class="src">
            {sourceLabel[o?.source ?? 'defaut']}
            {#if o?.url}<a href={o.url} target="_blank" rel="noreferrer noopener" class="ext">page<Icon icon={ExternalLink} size={14} /></a>{/if}
          </div>
          {#if o?.excerpt}
            <details class="exc"><summary>Voir l’extrait</summary><pre>{o.excerpt}</pre></details>
          {/if}
          {#if options}
            <div class="pick">
              <span class="muted">À choisir :</span>
              {#each options as c, i (i)}
                <button type="button" class="chip" title={c.excerpt} onclick={() => choose(k, c)}>{c.values[k]} ({labelName[c.label]})</button>
              {/each}
            </div>
          {/if}
        </div>
      {/each}
    </div>
  </Section>

<style>
  .muted { color: var(--muted); }
  .samp { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--s5) var(--s4); }
  .sk { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .sk :global(.mono-in input) { font-family: var(--mono); }
  .src { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); color: var(--muted); font-size: var(--fs-sm); }
  .ext { display: inline-flex; align-items: center; gap: 2px; }
  .exc summary { cursor: pointer; color: var(--accent); font-size: var(--fs-sm); width: fit-content; }
  .exc pre {
    margin: var(--s2) 0 0;
    padding: var(--s2) var(--s3);
    max-height: 200px;
    overflow: auto;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: var(--r);
    color: var(--muted);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .pick { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); font-size: var(--fs-sm); margin-top: var(--s1); }
  .chip {
    height: 28px;
    min-height: 0;
    padding: 0 var(--s2);
    border: 1px solid var(--line-strong);
    border-radius: var(--r);
    background: var(--raised);
    color: var(--text);
    font: inherit;
    font-size: var(--fs-sm);
    font-weight: 400;
    font-variant-numeric: tabular-nums;
    filter: none;
    cursor: pointer;
  }
  .chip:hover { border-color: var(--accent); color: var(--accent); }

  @media (max-width:1279px) { .samp {grid-template-columns: minmax(0, 1fr)} }
  @media (max-width:767px) { .chip {height:var(--touch);padding:0 var(--s3)} }
</style>
