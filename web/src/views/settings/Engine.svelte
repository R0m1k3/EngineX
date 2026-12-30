<script lang="ts">
  import { poll } from '../../lib/poll';
  import { octets, stamp } from '../../lib/ui/format';
  import { onDestroy } from 'svelte';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Download from '@lucide/svelte/icons/download';
  import Undo2 from '@lucide/svelte/icons/undo-2';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import Button from '../../lib/ui/Button.svelte';
  import Switch from '../../lib/ui/Switch.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import ProgressBar from '../../lib/ui/ProgressBar.svelte';
  import Section from './Section.svelte';
  import Note from './Note.svelte';
  import AppUpdate from './AppUpdate.svelte';
  import { confirmDialog } from '../../lib/ui/dialog.svelte';
  import {
    engineInventory, checkDriver, installDriver, labJob, cancelLab, engine, checkVersion, installVersion, useVersion, rollbackVersion, deleteVersion, setAutoUpdate,
    driverName, message, jobError, JOB_KIND, JOB_STEP, forceEngineJob,
    type Versions, type EngineInfo, type DriverState, type Driver, type LabJob,
  } from '../../lib/api';

  let v = $state<Versions | null>(null);
  let info = $state<EngineInfo | null>(null);
  let error = $state('');
  let checking = $state(false);
  let drivers = $state<DriverState[]>([]);
  let lab = $state<LabJob | null>(null);
  let testing = $state<Driver | null>(null);
  let diagnostics = $state<Partial<Record<Driver, string>>>({});
  const states = {ready: 'En service', installed: 'Installé', missing: 'Absent', lab_offline: 'Banc non connecté', lab_connected: 'Banc connecté'};
  const jobs = {queued: 'En attente', running: 'En cours', cancelling: 'Arrêt demandé', cancelled: 'Annulé', done: 'Terminé', failed: 'Échec', unknown: 'Arrêt à vérifier sur le banc'};
  const actions = { check: 'Contrôle', test: 'Essai', install: 'Installation' };
  const labBusy = $derived(lab && ['queued', 'running', 'cancelling', 'unknown'].includes(lab.status));

  async function installLocal(name: Driver, model?: 'qwen38-27b') {
    const where = ', sur le disque des téléchargements s’il a la place, sinon dans /models';
    const size = model ? `836 Mo pour le moteur s’il manque et 19,5 Go pour les poids INT4 de Qwen3.8-27B${where}` : name === 'qengine' ? `1,2 Go pour le moteur s’il manque et 63,3 Go pour les poids de NemoChonk${where}` : name === 'strata' ? '734 Mo' : '1,5 Go';
    if (await confirmDialog(`EngineX téléchargera ${size}. Le modèle en service restera chargé. Un essai du preset sera nécessaire avant la première session.`, {title: `Installer ${driverName(name)}`, confirm: 'Installer'})) {
      await run(() => installDriver(name, model));
    }
  }
  async function diagnose(name: Driver) {
    testing = name;
    try {
      const result = await checkDriver(name);
      diagnostics[name] = result.ok
        ? `${result.build ?? 'Version inconnue'} · ${result.gpus == null ? 'Démarrage vérifié' : result.gpus + ' GPU détecté(s)'}`
        : result.message ?? 'Contrôle en échec.';
    } catch (e) {
      diagnostics[name] = message(e);
    } finally {
      testing = null;
    }
  }

  async function load() {
    try {
      const [inventory, current] = await Promise.all([engineInventory(), engine()]);
      v = inventory.versions;
      drivers = inventory.engines;
      lab = inventory.lab_jobs[0] ?? null;
      info = current;
      error = '';
    } catch (e) {
      error = message(e);
    }
  }

  async function run(fn: () => Promise<unknown>) {
    error = '';
    try {
      await fn();
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  // Coupe les requêtes en cours (les tours concernés finissent en erreur).
  async function force() {
    const ok = await confirmDialog(
      'Les réponses du modèle en cours sont interrompues : les tours concernés (sessions, Tester, agents) finissent en erreur.',
      { title: 'Forcer maintenant ?', confirm: 'Forcer', danger: true },
    );
    if (!ok) return;
    try {
      await forceEngineJob();
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  async function check() {
    checking = true;
    await run(checkVersion);
    checking = false;
  }

  const date = stamp;
  let running = $derived(!!v?.job && !v.job.finished);
  // Même build que l'image ou qu'une version installée : rien à installer.
  let newer = $derived(!!v?.latest && !v.installed.some((i) => i.tag === v?.latest?.tag || i.build === v?.latest?.build));

  onDestroy(poll(load, 1500));
</script>

{#if error}<div class="err"><Note tone="danger">{error}</Note></div>{/if}

{#if v && info}
  <AppUpdate />
  <Section title="Moteurs disponibles" text="Vous choisissez le moteur et ses réglages dans chaque preset.">
    {#if info.loaded && info.state.state === 'ready'}
      <p class="line">{driverName(info.loaded.engine)} en service avec <a href={`#presets/${info.loaded.id}`}>{info.loaded.name}</a>.</p>
    {:else if info.state.state === 'starting'}
      <p class="line">Chargement du <a href={`#presets/${info.state.preset_id}`}>preset n° {info.state.preset_id}</a> en cours.</p>
    {:else if info.state.state === 'stopped'}
      <p class="line">Moteur arrêté. <a href="#presets">Charger un preset</a></p>
    {/if}
    {#each drivers as d (d.name)}
      <div class="driver">
        <div>
          <strong>{driverName(d.name)}</strong>
          <span class="muted"> · {d.installable && !d.installed ? 'À installer' : states[d.status]}</span>
          {#if d.in_use && info.build}<span> · {info.build}</span>{/if}
          {#if d.name === 'maxwell'}<p class="hint">Réservé aux modèles maxwell-moe.</p>{/if}
          {#if diagnostics[d.name]}<p class="hint" role="status">{diagnostics[d.name]}</p>{/if}
        </div>
        {#if d.name === 'qengine' && d.qengine_weights}
          <div class="acts">
            {#if !d.qengine_weights.nemochonk}
              <Button size="sm" icon={Download} disabled={running || !!testing} onclick={() => installLocal(d.name)}>Installer NemoChonk</Button>
            {:else}
              <span class="hint">NemoChonk installé</span>
            {/if}
            {#if !d.qengine_weights.qwen38_27b}
              <Button size="sm" icon={Download} disabled={running || !!testing} onclick={() => installLocal(d.name, 'qwen38-27b')}>Installer Qwen3.8-27B</Button>
            {:else}
              <span class="hint">Qwen3.8-27B installé</span>
            {/if}
          </div>
        {/if}
        {#if d.installable && !d.installed && !d.qengine_weights}
          <Button size="sm" icon={Download} disabled={running || !!testing} onclick={() => installLocal(d.name)}>Installer</Button>
        {:else if d.installed}
          <Button size="sm" variant="ghost" disabled={running || !!testing} onclick={() => diagnose(d.name)}>
            {testing === d.name ? 'Contrôle en cours…' : 'Contrôler'}
          </Button>
        {/if}
        {#each d.profiles as profile (profile.preset_id)}
          <div class="acts">
            <a href={`#presets/${profile.preset_id}`}>Preset n° {profile.preset_id}</a>
            <Button size="sm" disabled={!!labBusy} onclick={() => run(() => labJob(profile, 'check'))}>Contrôler</Button>
            {#if profile.installed}
              <Button size="sm" disabled={!!labBusy} onclick={() => run(() => labJob(profile, 'test'))}>Essayer sur le banc</Button>
            {:else if profile.can_install}
              <Button size="sm" disabled={!!labBusy} onclick={() => run(() => labJob(profile, 'install'))}>Installer sur le banc</Button>
            {/if}
          </div>
        {/each}
      </div>
    {/each}
    {#if lab}
      <div class="acts" role="status">
        <span>{actions[lab.action]} · {driverName(lab.engine)} · {lab.contact_lost ? 'Connexion perdue' : jobs[lab.status]}</span>
        {#if lab.result}<span>{(lab.result.elapsed_ms / 1000).toFixed(1)} s · code {lab.result.code}</span>{/if}
        {#if lab.status === 'running' || lab.status === 'queued'}
          <Button size="sm" onclick={() => run(() => cancelLab(lab!.id))}>Annuler</Button>
        {/if}
      </div>
    {/if}
    <p class="hint">Après installation, ouvrez <a href="#presets">Presets</a> et cliquez sur « Essayer ». EngineX vérifie la réponse et un appel d’outil avant d’autoriser les sessions avec ce moteur.</p>
  </Section>

  <Section title="Mise à jour automatique" text="Une nouvelle version n’est installée qu’au repos : 10 min sans requête.">
    <Switch checked={info.auto_update} disabled={v.env_override} onchange={(c) => run(() => setAutoUpdate(c))}>
      Installer automatiquement les nouvelles versions de llama.cpp
    </Switch>
    {#if info.pending}
      <p class="line">{info.pending.build} en attente de repos depuis le {date(info.pending.since)}</p>
    {/if}
    {#if info.auto_last}
      <p class="line" class:okc={info.auto_last.ok} class:bad={!info.auto_last.ok}>
        {info.auto_last.tag.replace('server-cuda-', '')}
        {info.auto_last.ok ? `installée le ${date(info.auto_last.at)}` : `écartée le ${date(info.auto_last.at)} : ${jobError(info.auto_last.message)}`}
      </p>
    {/if}
    {#if info.skipped.length}
      <p class="hint">Versions écartées (plus retentées seules ; une installation à la main les remet en jeu) : <span class="mono">{info.skipped.join(', ')}</span></p>
    {/if}
  </Section>

  <Section title="llama.cpp" text="Le moteur qui charge les modèles. Chaque version est testée avant d’être utilisée.">
    {#if v.env_override}<Note tone="warn">Binaire imposé par ENGINEX_LLAMA_BIN : les boutons de changement sont désactivés.</Note>{/if}
    <dl class="kv">
      <dt>Actif</dt>
      <dd><span class="mono">{v.active}</span>{#if v.previous}<span class="muted"> (précédent : <span class="mono">{v.previous}</span>)</span>{/if}</dd>
      <dt>Dernière publiée</dt>
      <dd>
        {#if v.latest}<span class="mono">{v.latest.tag}</span>{#if !newer} <Badge>installée</Badge>{/if}{:else}<span class="muted">non vérifiée</span>{/if}
      </dd>
    </dl>
    <div class="acts">
      <Button icon={RefreshCw} onclick={check} busy={checking}>Vérifier</Button>
      {#if newer}<Button variant="primary" icon={Download} onclick={() => run(() => installVersion(v?.latest?.tag))} disabled={running || v.env_override}>Installer {v.latest?.build}</Button>{/if}
      {#if v.previous}<Button icon={Undo2} onclick={() => run(rollbackVersion)} disabled={running || v.env_override}>Revenir à la précédente</Button>{/if}
    </div>
    {#if v.job}
      <div class="job">
        <p class="line">
          {JOB_KIND[v.job.kind]}{v.job.tag && ['install', 'install_native', 'use', 'rollback', 'auto_update'].includes(v.job.kind) ? ` de ${v.job.tag}` : ''} :
          <span class:okc={v.job.step === 'done'} class:bad={v.job.step === 'failed'}>{JOB_STEP[v.job.step]}</span>
          {#if v.job.step === 'download' && v.job.total_bytes}<span class="muted num"> {octets(v.job.done_bytes)} / {octets(v.job.total_bytes)}</span>{/if}
        </p>
        {#if v.job.step === 'wait_requests'}
          <Button size="sm" variant="danger" onclick={force}>Forcer maintenant</Button>
        {/if}
        {#if v.job.step === 'download' && v.job.total_bytes}
          <ProgressBar value={v.job.done_bytes} max={v.job.total_bytes} label="Téléchargement" />
        {/if}
        {#if v.job.error}<Note tone="danger">{jobError(v.job.error)}</Note>{/if}
        {#if v.job.message}<p class="line okc">{v.job.message}</p>{/if}
      </div>
    {/if}
  </Section>

  <Section title="Versions installées" text="Revenir à une version déjà testée ne télécharge rien.">
    <table class="tbl">
      <thead><tr><th>Version</th><th>Build</th><th>Installée le</th><th>Dernier test</th><th><span class="sr-only">Actions</span></th></tr></thead>
      <tbody>
        {#each v.installed as i (i.tag)}
          <tr>
            <td><span class="mono">{i.tag}</span>{#if i.tag === v.active} <Badge tone="ok">actif</Badge>{/if}</td>
            <td class="num" data-l="Build">{i.build}</td>
            <td class="num" data-l="Installée le">{date(i.installed_at)}</td>
            <td data-l="Dernier test">
              {#if i.last_test?.ok}<span class="okc">OK</span><span class="muted">, {i.last_test.gpus} carte(s){i.last_test.has_fit ? ', --fit' : ', sans --fit'}</span>
              {:else if i.last_test}<span class="bad">{i.last_test.message ?? i.last_test.code}</span>
              {:else}<span class="muted">aucun</span>{/if}
            </td>
            <td class="act">
              {#if i.tag !== v.active}
                <Button size="sm" onclick={() => run(() => useVersion(i.tag))} disabled={running || v.env_override}>Utiliser</Button>
                {#if i.tag !== 'image'}<Button size="sm" variant="ghost" icon={Trash2} label="Supprimer {i.tag}" onclick={() => run(() => deleteVersion(i.tag))} disabled={running} />{/if}
              {/if}
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  </Section>
{/if}

<style>
  .err { padding: var(--s4) var(--s6) 0; }
  .line { margin: 0; font-size: var(--fs-sm); }
  .driver { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--s2); border-top: 1px solid var(--line); padding-top: var(--s3); font-size: var(--fs-sm); }
  .driver .acts { flex-basis: 100%; align-items: center; }
  .hint { margin: 0; color: var(--muted); font-size: var(--fs-sm); }
  .muted { color: var(--muted); }
  .okc { color: var(--accent); }
  .bad { color: var(--danger); }
  .kv { display: grid; grid-template-columns: max-content 1fr; gap: var(--s2) var(--s5); margin: 0; font-size: var(--fs-sm); }
  .kv dt { color: var(--muted); }
  .kv dd { margin: 0; display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); overflow-wrap: anywhere; }
  .acts { display: flex; gap: var(--s2); flex-wrap: wrap; }
  .job { display: flex; flex-direction: column; gap: var(--s2); padding-top: var(--s3); border-top: 1px solid var(--line); }
  .tbl { width: 100%; border-collapse: collapse; font-size: var(--fs-sm); }
  .tbl th { text-align: left; font-weight: 400; color: var(--muted); padding: 0 var(--s3) var(--s2) 0; border-bottom: 1px solid var(--line); }
  .tbl td { padding: var(--s2) var(--s3) var(--s2) 0; border-bottom: 1px solid var(--line); vertical-align: middle; }
  .tbl tbody tr:hover { background: none; }
  .act { white-space: nowrap; text-align: right; padding-right: 0 !important; }
  .act :global(.btn) { margin-left: var(--s1); }
  @media (max-width: 767px) {
    .err { padding: var(--s4) var(--s4) 0; }
    .acts :global(.btn) { height: var(--touch); }
    .tbl thead { display: none; }
    .tbl, .tbl tbody, .tbl tr, .tbl td { display: block; }
    .tbl tr { padding: var(--s3) 0; border-bottom: 1px solid var(--line); }
    .tbl td { border: 0; padding: 2px 0; }
    .tbl td[data-l] { display: flex; justify-content: space-between; gap: var(--s3); }
    .tbl td[data-l]::before { content: attr(data-l); color: var(--muted); }
    .act { text-align: left; padding-top: var(--s2) !important; }
    .act :global(.btn) { height: var(--touch); margin: 0 var(--s2) 0 0; }
  }
</style>
