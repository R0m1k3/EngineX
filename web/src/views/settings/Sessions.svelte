<script lang="ts">
  import { stamp } from '../../lib/ui/format';
  import Button from '../../lib/ui/Button.svelte';
  import Select from '../../lib/ui/Select.svelte';
  import Input from '../../lib/ui/Input.svelte';
  import Textarea from '../../lib/ui/Textarea.svelte';
  import Switch from '../../lib/ui/Switch.svelte';
  import StatusDot from '../../lib/ui/StatusDot.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import Section from './Section.svelte';
  import Note from './Note.svelte';
  import {
    harnessOptions, type Harness, sandboxStatus, sandboxPull, sessionSettings, saveSessionSettings, message, type SandboxStatus,
  } from '../../lib/api';

  let status = $state<SandboxStatus | null>(null);
  let harness = $state<Harness>('codex');
  let ready = $state(false);
  let saving = $state(false);
  let idle = $state(10);
  let max = $state(3);
  let verifyOn = $state(true);
  let fixes = $state(3);
  let appCheck = $state(true);
  let memoryAuto = $state(true);
  let gitName = $state('');
  let gitEmail = $state('');
  let diskPct = $state(90);
  let lanCut = $state(true);
  let lanAllow = $state('');
  let error = $state('');

  async function load() {
    try {
      const s = await sessionSettings();
      harness = s.harness ?? 'codex';
      ready = true;
      idle = s.idle_minutes;
      max = s.max;
      verifyOn = s.verify_enabled ?? true;
      fixes = s.verify_max_fixes ?? 3;
      appCheck = s.verify_app_check ?? true;
      memoryAuto = s.memory_auto ?? true;
      gitName = s.git_name ?? '';
      gitEmail = s.git_email ?? '';
      diskPct = s.disk_alert_pct ?? 90;
      lanCut = s.lan_cut ?? true;
      lanAllow = (s.lan_allow ?? []).join('\n');
      status = await sandboxStatus();
      error = '';
    } catch (e) {
      error = message(e);
    }
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!ready || saving) return;
    saving = true;
    error = '';
    try {
      const s = await saveSessionSettings({
        harness,
        idle_minutes: idle,
        max,
        verify_enabled: verifyOn,
        verify_max_fixes: fixes,
        verify_app_check: appCheck,
        memory_auto: memoryAuto,
        git_name: gitName.trim() || undefined,
        git_email: gitEmail.trim() || undefined,
        disk_alert_pct: diskPct,
        lan_cut: lanCut,
        lan_allow: lanAllow.split(/[\s,;]+/),
      });
      idle = s.idle_minutes;
      max = s.max;
      lanAllow = (s.lan_allow ?? []).join('\n');
      toast('Réglages des sessions enregistrés.', 'ok');
      status = await sandboxStatus();
    } catch (err) {
      error = message(err);
    } finally {
      saving = false;
    }
  }

  let pulling = $state(false);
  async function pullNow() {
    pulling = true;
    const before = status?.image.codex;
    try {
      status = await sandboxPull();
      const { codex, last_pull_error } = status.image;
      if (last_pull_error) toast(`Échec de la mise à jour : ${last_pull_error}`, 'error');
      else if (codex && codex !== before) toast(`Codex ${codex} installé. Les prochaines sandboxes l’utilisent.`, 'ok');
      else toast(codex ? `Codex ${codex} est déjà installé, rien de plus récent à télécharger.` : 'Image à jour.', 'ok');
    } catch (e) {
      toast(message(e), 'error');
    } finally {
      pulling = false;
    }
  }

  const date = (t: number | null) => (t ? stamp(t) : 'jamais');
  load();
</script>

{#if error}<div class="err"><Note tone="danger">{error}</Note></div>{/if}

<form onsubmit={save}>
  <Section title="Harnais" text="Vous pouvez choisir un autre harnais à la création d’une session. Les conversations existantes gardent le leur.">
    <Select label="Harnais des nouvelles sessions" options={harnessOptions} size="lg" bind:value={harness} disabled={!ready || saving} />
    {#if harness === 'codex'}
      <p class="small muted">Codex prend en charge les demandes d’accord, les images et les outils MCP.</p>
    {:else}
      <Note tone="warn">Mode expérimental. Les commandes s’exécutent automatiquement dans la sandbox, sans demande d’accord.</Note>
      <p class="small muted">{harness === 'openhands' ? 'OpenHands utilise le terminal et son éditeur de fichiers.' : 'mini-SWE-agent travaille dans le terminal, avec 3 minutes au plus par commande.'}
        Le harnais reprend les échanges récents et lit la mémoire du projet. Les images, le coffre, les outils MCP et la mise à jour automatique de la mémoire sont indisponibles.</p>
    {/if}
  </Section>

  <Section title="Sandboxes" text="Chaque session démarre sa sandbox Docker au premier message. Le code et l’historique sont conservés.">
    <div class="g2">
      <Input label="Arrêt après inactivité" unit="min" hint="5 à 1440, sans tour en cours" type="number" min="5" max="1440" bind:value={idle} required />
      <Input label="Sandboxes actives en même temps" hint="1 à 10" type="number" min="1" max="10" bind:value={max} required />
    </div>
  </Section>

  {#if status?.backend !== 'local'}
    <Section title="Réseau local" text="Les sessions gardent Internet, mais n’atteignent plus votre box, votre NAS ni la machine d’EngineX.">
      <Switch bind:checked={lanCut}>Couper le réseau local</Switch>
      {#if lanCut}
        {#if status?.lan.error}<Note tone="warn">Pas encore coupé : {status.lan.error}.</Note>{/if}
        <Textarea
          label="Adresses permises"
          hint="Une par ligne : 192.168.1.20, 192.168.1.20:5432, 192.168.1.0/24 ou nas.lan"
          bind:value={lanAllow}
          rows={3}
          mono
          spellcheck={false}
        />
        <p class="small muted">Les adresses déjà données à EngineX restent ouvertes : serveurs MCP, et adresses du Coffre (base de données, Gitea…).
          Un changement s’applique au message suivant.</p>
      {/if}
    </Section>
  {/if}

  <Section title="Vérification" text="EngineX vérifie les fichiers modifiés et renvoie les échecs au harnais.">
    <Switch bind:checked={verifyOn}>Vérifier après chaque tour qui change des fichiers</Switch>
    <div class="g2">
      <Input label="Corrections automatiques au plus" hint="0 à 10" type="number" min="0" max="10" bind:value={fixes} required disabled={!verifyOn} />
    </div>
    <Switch bind:checked={appCheck}>Essai de l’app au navigateur avec Codex après une modification de l’interface</Switch>
    <p class="small muted">Si l’agent ne l’a pas ouverte lui-même : un tour de plus, un seul par message ; demande le navigateur de la stack.</p>
  </Section>

  <Section title="Mémoire" text="Dans les sessions Codex, la mémoire peut être mise à jour avant l’arrêt pour inactivité.">
    <Switch bind:checked={memoryAuto}>Mettre à jour la mémoire en fin de session</Switch>
  </Section>

  <Section title="Git" text="Auteur des commits faits par EngineX dans les dépôts des topics.">
    <div class="g2">
      <Input label="Nom git des commits" bind:value={gitName} placeholder="EngineX" maxlength={100} />
      <Input label="E-mail git" type="email" bind:value={gitEmail} placeholder="enginex@localhost" maxlength={200} />
    </div>
  </Section>

  <Section title="Disque" text="Bandeau sur les pages Fichiers et Système ; les fichiers des sessions sont gardés jusqu’à leur suppression.">
    <div class="g2">
      <Input label="Alerte disque de /data au-delà de" unit="%" hint="50 à 99" type="number" min="50" max="99" bind:value={diskPct} required />
    </div>
  </Section>

  <div class="savebar"><Button type="submit" disabled={!ready || saving} variant="primary">{saving ? 'Enregistrement…' : 'Enregistrer'}</Button></div>
</form>

{#if status}
  <Section title="État" text="Ce que voit EngineX de Docker en ce moment.">
    <dl class="kv">
      <dt>Mode</dt>
      <dd>{status.backend === 'docker' ? 'Docker' : 'Local, sans isolation (développement)'}</dd>
      {#if status.backend === 'docker'}
        <dt>Docker</dt>
        <dd>
          <span class="st"><StatusDot kind={status.docker.reachable ? 'ok' : 'err'} />{status.docker.reachable ? 'joignable' : 'injoignable'}</span>
          {#if status.docker.error}<div class="sub mono">{status.docker.error}</div>{/if}
        </dd>
        <dt>Dossier /data sur l’hôte</dt>
        <dd>
          {#if status.host_data.path}<code>{status.host_data.path}</code>{:else}<span class="bad">introuvable</span>{/if}
          {#if status.host_data.error}<div class="sub mono">{status.host_data.error}</div>{/if}
        </dd>
        <dt>Image devbox</dt>
        <dd>
          <code>{status.image.name}</code>
          <span class="st">
            <StatusDot kind={status.image.present ? 'ok' : 'off'} />
            {status.image.present ? 'présente' : 'pas encore téléchargée (au premier message)'}
          </span>
        </dd>
        <dt>Codex</dt>
        <dd>
          {#if status.image.codex}
            {@const { codex, latest } = status.image}
            {@const late = !!latest && latest !== codex}
            <span class="st"><StatusDot kind={late ? 'warn' : 'ok'} />{codex}{latest && !late ? ', la dernière version' : ''}</span>
            {#if late}<div class="sub">La version {latest} est sortie. Elle s’installera seule après ses essais avec EngineX.</div>{/if}
          {/if}
          <div class="sub">Mise à jour automatique, vérifiée toutes les heures. Dernière vérification : {date(status.image.last_pull_at)}</div>
          <Button size="sm" variant="secondary" disabled={pulling} onclick={pullNow}>{pulling ? 'Vérification…' : 'Vérifier maintenant'}</Button>
          {#if status.image.last_pull_error}<div class="sub bad">Échec de la mise à jour : {status.image.last_pull_error}</div>{/if}
        </dd>
      {/if}
      <dt>Sandboxes actives</dt>
      <dd class="num">{status.live}</dd>
    </dl>
  </Section>
{/if}

<style>
  .err { padding: var(--s4) var(--s6) 0; }
  .g2 { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--s4); }
  .savebar {
    position: sticky;
    bottom: 0;
    z-index: 1;
    display: flex;
    padding: var(--s3) var(--s6) var(--s3) calc(var(--s6) + 220px + var(--s8));
    background: var(--panel);
    border-bottom: 1px solid var(--line);
  }
  @media (max-width: 1023px) { .savebar { padding-left: var(--s4); } }
  .kv { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: var(--s3) var(--s5); margin: 0; font-size: var(--fs-sm); }
  .kv dt { color: var(--muted); }
  .kv dd { margin: 0; display: flex; flex-direction: column; align-items: flex-start; gap: var(--s1); overflow-wrap: anywhere; }
  .st { display: inline-flex; align-items: center; gap: var(--s2); }
  .sub { color: var(--muted); }
  .bad { color: var(--danger); }
  @media (max-width: 767px) {
    .err { padding: var(--s4) var(--s4) 0; }
    .g2 { grid-template-columns: minmax(0, 1fr); }
    .g2 :global(.box) { height: var(--touch); }
    .savebar { padding: var(--s3) var(--s4); bottom: 0; }
    .savebar :global(.btn) { height: var(--touch); flex: 1; }
    .kv { grid-template-columns: minmax(0, 1fr); gap: var(--s1); }
    .kv dd { margin-bottom: var(--s3); }
  }
</style>
