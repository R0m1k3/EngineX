<script lang="ts">
  import { poll } from '../../lib/poll';
  import { stamp } from '../../lib/ui/format';
  import { onDestroy } from 'svelte';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Download from '@lucide/svelte/icons/download';
  import Undo2 from '@lucide/svelte/icons/undo-2';
  import Button from '../../lib/ui/Button.svelte';
  import Switch from '../../lib/ui/Switch.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import Section from './Section.svelte';
  import Note from './Note.svelte';
  import { confirmDialog } from '../../lib/ui/dialog.svelte';
  import {
    appVersion, appCheck, appUpdate, appRollback, appAuto, appHealthBuild, message, ApiError, type AppVersion,
  } from '../../lib/api';

  let v = $state<AppVersion | null>(null);
  let error = $state('');
  let checking = $state(false);
  // Le serveur redémarre : on attend qu'il réponde avec un autre build (ou de nouveau, après une coupure).
  let restarting = $state(false);
  let buildBefore = 0;
  let cut = false;
  let stopped = false;
  let info = $state('');

  const WAIT_MS = 3 * 60 * 1000;
  let updateAsked = false;
  let since = 0;

  async function load() {
    if (restarting) return watch();
    try {
      v = await appVersion();
      error = '';
      if (updateAsked) settle();
    } catch (e) {
      // Seule une coupure réseau veut dire « le serveur repart » ; une erreur HTTP s'affiche.
      if (updateAsked && !(e instanceof ApiError)) startRestart();
      else {
        updateAsked = false;
        error = message(e);
      }
    }
  }

  // Le serveur répond avec le même build : sans téléchargement ni build en attente, rien ne sera appliqué.
  function settle() {
    if (!v || v.updating || v.pending !== null || v.build !== buildBefore) return;
    updateAsked = false;
    if (v.last_check && !v.last_check.ok) error = v.last_check.message;
    else info = v.last_check?.message ?? '';
  }

  function startRestart() {
    restarting = true;
    cut = false;
    since = Date.now();
  }

  function endWait(msg: string) {
    restarting = false;
    updateAsked = false;
    error = msg;
  }

  async function watch() {
    if (Date.now() - since > WAIT_MS) {
      return endWait('La mise à jour n’a pas abouti dans les temps : consultez le fil de notifications.');
    }
    const b = await appHealthBuild();
    if (stopped) return;
    if (b === null) cut = true;
    else if (b !== buildBefore) location.reload();
    else if (cut) {
      // Revenu avec le même build : la mise à jour n'a pas été appliquée.
      restarting = false;
      updateAsked = false;
      await load();
      if (!error) info = v?.last_check?.message ?? '';
    }
  }

  async function run(fn: () => Promise<unknown>) {
    error = '';
    try {
      await fn();
      v = await appVersion();
    } catch (e) {
      error = message(e);
    }
  }

  async function check() {
    checking = true;
    error = '';
    try {
      v = await appCheck();
    } catch (e) {
      error = message(e);
    }
    checking = false;
  }

  async function update() {
    error = '';
    try {
      buildBefore = v?.build ?? 0;
      info = '';
      updateAsked = true;
      await appUpdate();
      v = await appVersion();
    } catch (e) {
      updateAsked = false;
      error = message(e);
    }
  }

  async function back() {
    const ok = await confirmDialog(
      'L’appli redémarre sur la version précédente (ou sur celle de l’image). Les tours en cours sont interrompus.',
      { title: 'Revenir à la version précédente ?', confirm: 'Revenir', danger: true },
    );
    if (!ok) return;
    error = '';
    try {
      buildBefore = v?.build ?? 0;
      await appRollback();
      updateAsked = true;
      startRestart();
    } catch (e) {
      error = message(e);
    }
  }

  let working = $derived(!!v?.updating);
  let canBack = $derived(!!v && (v.previous !== null || v.from_update));
  let offer = $derived(!!v?.latest && !v.latest.blocked && v.pending !== v.latest.build);

  onDestroy(() => {
    stopped = true;
  });
  onDestroy(poll(load, 1500));
</script>

{#if v}
  <Section title="Application" text="La mise à jour remplace l’appli sans toucher à l’image ni au moteur ; elle est appliquée dès qu’aucun tour ne tourne.">
    {#if error}<Note tone="danger">{error}</Note>{/if}
    {#if info && !restarting}<Note tone="info">{info}</Note>{/if}
    {#if restarting}
      <Note tone="info">Redémarrage… la page se recharge dès que la nouvelle version répond.</Note>
    {/if}
    <dl class="kv">
      <dt>Version</dt>
      <dd>
        <span class="mono">build {v.build}{v.revision === 'dev' ? ' (dev)' : ` (${v.revision})`}</span>
        <Badge>{v.from_update ? 'mise à jour' : 'image'}</Badge>
        {#if v.from_update}<span class="muted">image : build {v.image_build}</span>{/if}
      </dd>
      <dt>Dernière vérification</dt>
      <dd>
        {#if v.last_check}
          <span class="num">{stamp(v.last_check.at)}</span>
          <span class:okc={v.last_check.ok} class:bad={!v.last_check.ok}>{v.last_check.message}</span>
        {:else}<span class="muted">jamais</span>{/if}
      </dd>
    </dl>

    {#if v.latest?.blocked}
      <Note tone="warn">
        Le build {v.latest.build} demande une image plus récente (build {v.latest.min_image_build} ou plus ; celle-ci est au build {v.image_build}).
        Mettez à jour l’image du conteneur, puis revenez ici.
      </Note>
    {:else if v.pending}
      <p class="line">Build {v.pending} téléchargé : il s’applique dès qu’aucun tour ne tourne.</p>
    {:else if v.latest}
      <p class="line">Build {v.latest.build} disponible <span class="muted mono">({v.latest.revision})</span></p>
    {/if}

    <div class="acts">
      <Button icon={RefreshCw} onclick={check} busy={checking} disabled={restarting}>Vérifier</Button>
      {#if offer}
        <Button variant="primary" icon={Download} onclick={update} busy={working} disabled={restarting}>Mettre à jour</Button>
      {/if}
      {#if canBack}
        <Button icon={Undo2} onclick={back} disabled={working || restarting}>Revenir à la version précédente</Button>
      {/if}
    </div>
    {#if offer}<p class="hint">Appliquée dès qu’aucun tour ne tourne.</p>{/if}

    <Switch checked={v.auto} disabled={restarting} onchange={(c) => run(() => appAuto(c))}>
      Installer les mises à jour de l’appli toutes seules
    </Switch>

    {#if v.skipped.length}
      <p class="hint">Builds écartés (ils n’ont pas démarré correctement, plus retentés) : <span class="mono">{v.skipped.join(', ')}</span></p>
    {/if}
  </Section>
{/if}

<style>
  .line { margin: 0; font-size: var(--fs-sm); }
  .hint { margin: 0; color: var(--muted); font-size: var(--fs-sm); }
  .muted { color: var(--muted); }
  .okc { color: var(--accent); }
  .bad { color: var(--danger); }
  .kv { display: grid; grid-template-columns: max-content 1fr; gap: var(--s2) var(--s5); margin: 0; font-size: var(--fs-sm); }
  .kv dt { color: var(--muted); }
  .kv dd { margin: 0; display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); overflow-wrap: anywhere; }
  .acts { display: flex; gap: var(--s2); flex-wrap: wrap; }
  @media (max-width: 767px) {
    .acts :global(.btn) { height: var(--touch); }
  }
</style>
