<script lang="ts">
  import { onDestroy } from 'svelte';
  import { poll } from '../../lib/poll';
  import { Button, Badge, stamp } from '../../lib/ui';
  import { cancelTrial, stopEngine, trials, message, driverName, type Trial } from '../../lib/api';
  import { status } from '../shell/status.svelte';
  let rows = $state<Trial[]>([]);
  let error = $state('');
  let loaded = $state(false);
  let busy = $state(false);
  const number = (v?: number | null) => v == null ? '—' : v.toLocaleString('fr-FR',{maximumFractionDigits:1});
  async function load() {
    try { rows = await trials(); loaded = true; error = ''; }
    catch (e) { error = message(e); }
  }
  onDestroy(poll(() => {
    if (!loaded || status.eng?.trial || rows.some(r => r.status === 'running')) return load();
  }, 2500));
  async function cancel() {
    busy = true;
    try { await cancelTrial(); await load(); }
    catch (e) { error = message(e); }
    finally { busy = false; }
  }
</script>

<section>
  <h2>Vitesse des presets</h2>
  <p>EngineX mesure le chargement puis la génération de 128 jetons. Pour ik_llama.cpp, Strata et QEngine, il vérifie d’abord une réponse courte et un appel d’outil.</p>
  <Button href="#presets">Choisir un preset à essayer</Button>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if loaded && !rows.length}<p>Aucun essai enregistré. Dans Presets, sélectionnez un modèle puis « Essayer ».</p>{/if}
  {#each rows as row (row.id)}
    {@const c = row.configuration}
    {@const r = row.result}
    <article>
      <h3>{c.name} · {driverName(c.engine)} <Badge>rév. {c.revision}</Badge></h3>
      <p>{stamp(row.created_at)} · {c.file} · {number(r?.n_ctx ?? (c.engine === 'qengine' ? c.driver_options?.qengine.ctx : null) ?? c.settings.ctx)} jetons · {c.build ?? 'Version inconnue'}</p>
      {#if row.status === 'running'}
        <Badge tone="warn">Essai en cours</Badge>
        <Button {busy} onclick={cancel}>Annuler et rétablir le moteur précédent</Button>
        <Button variant="danger" disabled={busy} onclick={async () => { try { await stopEngine(); await load(); } catch(e) {error = message(e);} }}>Arrêter sans rétablir</Button>
      {:else if r}
        <dl>
          <div><dt>Chargement</dt><dd>{number(r.load_ms)} ms</dd></div>
          {#if r.text_ok}
          <div><dt>Réponse attendue</dt><dd>Vérifiée</dd></div>
          <div><dt>Appel d’outil</dt><dd>{r.tools_ok ? 'Vérifié' : 'Non vérifié'}</dd></div>
          <div><dt>Deux requêtes</dt><dd>{number(r.total_ms)} ms</dd></div>
          {:else}
          <div><dt>Premier texte</dt><dd>{r.first_text_ms == null ? 'Non mesuré' : number(r.first_text_ms) + ' ms'}</dd></div>
          <div><dt>Requête complète</dt><dd>{number(r.total_ms)} ms</dd></div>
          {/if}
          {#if !r.text_ok || r.predicted_per_second != null}
          <div><dt>Lecture</dt><dd>{number(r.prompt_per_second)} j/s</dd></div>
          <div><dt>Génération</dt><dd>{number(r.predicted_per_second)} j/s</dd></div>
          {/if}
          {#if r.draft_n}
          <div><dt>Brouillons acceptés</dt><dd>{Math.round(100 * (r.draft_n_accepted ?? 0) / r.draft_n)} %</dd></div>
          {/if}
        </dl>
        <p>Contexte effectif {number(r.n_ctx ?? null)} · Outils {r.tools_ok == null ? 'non vérifiés' : r.tools_ok ? 'détectés' : 'indisponibles'}
          {#each r.gpus ?? [] as g} · {g.name} {number(g.used_mib)} / {number(g.total_mib)} Mio{/each}
        </p>
        {#if r.fallback}<p>Repli sans brouillon. {r.fallback[1]}</p>{/if}
      {:else}
        <Badge tone="danger">{row.status === 'interrupted' ? 'Interrompu' : 'Essai sans résultat'}</Badge>
        <p>{row.error}</p>
      {/if}
      <details><summary>Configuration de cet essai</summary><pre>{JSON.stringify(c,null,2)}</pre></details>
    </article>
  {/each}
</section>
<style>
  section {padding: var(--s5); max-width:1100px; overflow-wrap:anywhere}
  h2,h3 {margin:0; font-size:var(--fs-lg)}
  p,dt {color:var(--muted); font-size:var(--fs-sm)}
  p {margin:6px 0 16px}
  article {margin-top:24px; padding-top:20px; border-top:1px solid var(--line)}
  dl {display:grid; grid-template-columns:repeat(auto-fit,minmax(125px,1fr)); gap:16px}
  dd {margin:4px 0; font-size:var(--fs-lg); font-weight:600; font-variant-numeric:tabular-nums}
  details {margin-top:14px; font-size:var(--fs-sm)}
  summary {cursor:pointer; color:var(--accent)}
  pre {white-space:pre-wrap}
</style>
