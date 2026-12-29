<script lang="ts">
  // Comparaison des presets : mêmes chiffres que le résumé d'un run, cumulés.
  import { harnessName, type BenchCaseDef, type BenchCompare } from '../../lib/api';
  import { EmptyState, Badge } from '../../lib/ui';
  import FlaskConical from '@lucide/svelte/icons/flask-conical';
  import { FAMILY, dur, pct, visual } from './shared';

  let { rows, defs }: { rows: BenchCompare[]; defs: BenchCaseDef[] } = $props();
  const label = (p: BenchCompare) => p.configuration ? harnessName(p.configuration) + ' · ' + p.configuration.name + ' · ' + p.configuration.engine + ' rév. ' + p.configuration.revision : p.preset + ' · configuration inconnue';
  const avgDur = (p: BenchCompare) => (p.summary.audited ? Math.round(p.summary.duration_s / p.summary.audited) : 0);
</script>

{#if rows.length === 0}
  <div class="pad"><EmptyState icon={FlaskConical} title="Rien à comparer" text="La comparaison se remplit à chaque test contrôlé." /></div>
{:else}
  <p class="faint pad">Les séries sont regroupées par harnais, preset, réglages et exercices. Pour comparer les harnais, lancez les cinq tests de code sans compétences.</p>
  <div class="scroll">
    <table class="grid">
      <thead>
        <tr><th>Harnais et preset</th><th class="num">Séries</th><th class="num">Réussis</th><th class="num">Résultat</th><th class="num">Visuel</th><th class="num">Durée moy.</th><th class="num">t/s</th></tr>
      </thead>
      <tbody>
        {#each rows as p, index (index)}
          <tr>
            <td>{label(p)}{#if p.skills} <Badge>avec compétences</Badge>{/if}</td>
            <td class="num">{p.runs}</td>
            <td class="num">{p.summary.passed} / {p.summary.audited}</td>
            <td class="num"><strong>{pct(p.summary.result)}</strong></td>
            <td class="num">{visual(p.summary.visual)}</td>
            <td class="num">{dur(avgDur(p))}</td>
            <td class="num">{p.summary.tps ? p.summary.tps.toFixed(1) : '—'}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>

  <h3 class="pad">Résultat par test</h3>
  <div class="scroll">
    <table class="grid">
      <thead>
        <tr><th>Test</th>{#each rows as p, index (index)}<th class="num">{label(p)}{#if p.skills}<br /><span class="faint small">avec compétences</span>{/if}</th>{/each}</tr>
      </thead>
      <tbody>
        {#each (['visual', 'code', 'tools'] as const) as fam (fam)}
          <tr class="fam"><td colspan={rows.length + 1}>{FAMILY[fam].label}</td></tr>
          {#each defs.filter((d) => d.family === fam) as d (d.key)}
            <tr>
              <td>{d.title}</td>
              {#each rows as p, index (index)}
                {@const x = p.cases.find((k) => k.key === d.key)}
                <td class="num" title={x ? `${x.passed} réussi(s) sur ${x.samples}` : ''}>
                  {x ? pct(x.result) : '—'}{#if x && fam === 'visual' && x.visual != null}<span class="faint">&nbsp;· {visual(x.visual)}</span>{/if}
                </td>
              {/each}
            </tr>
          {/each}
        {/each}
      </tbody>
    </table>
  </div>
{/if}

<style>
  .pad { padding: var(--sp-4, 16px); margin: 0; }
  h3.pad { padding-bottom: 0; font-size: var(--fs-md, 1rem); }
  .scroll { overflow-x: auto; padding: 0 var(--sp-4, 16px); }
  .grid { width: 100%; border-collapse: collapse; font-size: var(--fs-sm); }
  .grid th, .grid td { text-align: left; padding: 8px; border-bottom: 1px solid var(--line); }
  .grid .num { text-align: right; font-variant-numeric: tabular-nums; white-space: nowrap; }
  .fam td { font-weight: 600; color: var(--muted); padding-top: 14px; }
  .small { font-size: var(--fs-xs, 0.75rem); font-weight: 400; }
  .faint { color: var(--faint, var(--muted)); }
</style>
