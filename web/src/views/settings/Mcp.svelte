<script lang="ts">
  import Blocks from '@lucide/svelte/icons/blocks';
  import Pencil from '@lucide/svelte/icons/pencil';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import Button from '../../lib/ui/Button.svelte';
  import Input from '../../lib/ui/Input.svelte';
  import Select from '../../lib/ui/Select.svelte';
  import Textarea from '../../lib/ui/Textarea.svelte';
  import Segmented from '../../lib/ui/Segmented.svelte';
  import Switch from '../../lib/ui/Switch.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import EmptyState from '../../lib/ui/EmptyState.svelte';
  import { confirmDialog } from '../../lib/ui/dialog.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import Section from './Section.svelte';
  import Note from './Note.svelte';
  import {
    mcpServers, createMcpServer, updateMcpServer, deleteMcpServer, vault, message, ApiError,
    type McpServer, type McpServerInput, type McpStart,
  } from '../../lib/api';

  let servers = $state<McpServer[]>([]);
  let secretNames = $state<string[]>([]);
  let error = $state('');
  // Formulaire (ajout ou modification de `editing`).
  let editing = $state<McpServer | null>(null);
  let kind = $state<'url' | 'command'>('url');
  let name = $state('');
  let url = $state('');
  let tokenEnv = $state('');
  let command = $state('');
  let args = $state('');
  let envVars = $state('');

  async function load() {
    try {
      servers = (await mcpServers()).servers;
      const v = await vault();
      secretNames = [...new Set(v.secrets.map((s) => s.name))].sort();
      error = '';
    } catch (e) {
      error = message(e);
    }
  }

  function reset() {
    editing = null;
    kind = 'url';
    name = url = tokenEnv = command = args = envVars = '';
  }

  function edit(s: McpServer) {
    editing = s;
    kind = s.url ? 'url' : 'command';
    name = s.name;
    url = s.url ?? '';
    tokenEnv = s.token_env ?? '';
    command = s.command ?? '';
    args = s.args.join('\n');
    envVars = s.env_vars.join(', ');
  }

  const body = (enabled: boolean): McpServerInput =>
    kind === 'url'
      ? { name: name.trim(), url: url.trim(), command: null, args: [], token_env: tokenEnv || null, env_vars: [], enabled }
      : {
          name: name.trim(), url: null, command: command.trim(), token_env: null, enabled,
          args: args.split('\n').map((a) => a.trim()).filter(Boolean),
          env_vars: envVars.split(/[\s,]+/).map((e) => e.trim()).filter(Boolean),
        };

  function explain(e: unknown) {
    if (e instanceof ApiError && e.code === 'invalid_name')
      return 'Nom refusé : minuscules, chiffres, - et _ (32 caractères au plus), et pas « enginex ».';
    if (e instanceof ApiError && e.code === 'name_taken') return 'Ce nom est déjà pris.';
    if (e instanceof ApiError && e.code === 'bad_request')
      return kind === 'url'
        ? 'Adresse refusée : elle doit commencer par http:// ou https://.'
        : 'Commande refusée : vérifiez la commande, les arguments et les noms des secrets (MAJUSCULES_ET_CHIFFRES).';
    return message(e);
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    error = '';
    try {
      if (editing) await updateMcpServer(editing.id, body(editing.enabled));
      else await createMcpServer(body(true));
      toast(`${name.trim()} enregistré. Il compte pour les sandboxes démarrées ensuite.`, 'ok');
      reset();
      await load();
    } catch (err) {
      error = explain(err);
    }
  }

  async function toggle(s: McpServer, on: boolean) {
    try {
      const { id, created_at: _c, updated_at: _u, last: _l, ...rest } = s;
      await updateMcpServer(id, { ...rest, enabled: on });
      await load();
    } catch (err) {
      error = message(err);
      await load();
    }
  }

  async function remove(s: McpServer) {
    const ok = await confirmDialog(`Supprimer le serveur MCP ${s.name} ? Une sandbox déjà démarrée le garde jusqu’à son arrêt.`, {
      title: 'Supprimer le serveur MCP', confirm: 'Supprimer', danger: true,
    });
    if (!ok) return;
    try {
      await deleteMcpServer(s.id);
      if (editing?.id === s.id) reset();
      toast(`${s.name} supprimé.`, 'ok');
      await load();
    } catch (err) {
      error = message(err);
    }
  }

  const tokenOptions = $derived([
    { value: '', label: 'Aucun' },
    ...secretNames.map((n) => ({ value: n, label: n })),
    ...(tokenEnv && !secretNames.includes(tokenEnv) ? [{ value: tokenEnv, label: `${tokenEnv} (absent du coffre)` }] : []),
  ]);
  const missing = (s: McpServer) =>
    [s.token_env, ...s.env_vars].filter((n): n is string => !!n && !secretNames.includes(n));
  const seconds = (ms: number) => `${(ms / 1000).toLocaleString('fr-FR', { maximumFractionDigits: 1 })} s`;
  const trouble = (l: McpStart) =>
    l.status === 'starting' ? `Pas prêt après ${seconds(l.ms)} : les sessions ne l’attendent plus.` : `N’a pas démarré : ${l.error ?? 'raison inconnue'}`;
  const summary = (s: McpServer) => s.url ?? [s.command, ...s.args].join(' ');
  load();
</script>

{#if error}<div class="err"><Note tone="danger">{error}</Note></div>{/if}

<Section
  title={editing ? `Modifier ${editing.name}` : 'Ajouter un serveur'}
  text="EX reçoit ses outils sous le nom mcp__<nom>__<outil>."
>
  <form class="form" onsubmit={save}>
    <div class="full">
      <Segmented label="Type de serveur" bind:value={kind} options={[{ value: 'url', label: 'Adresse (HTTP)' }, { value: 'command', label: 'Commande' }]} />
    </div>
    <Input label="Nom" class="mono-in" bind:value={name} placeholder="github" pattern="[a-z0-9][a-z0-9_\-]*" maxlength={32} required />
    {#if kind === 'url'}
      <Input label="Adresse" class="mono-in" type="url" bind:value={url} placeholder="https://exemple.com/mcp" maxlength={2048} required />
      <Select label="Jeton (secret du coffre)" bind:value={tokenEnv} options={tokenOptions} hint="Envoyé en Authorization: Bearer." />
    {:else}
      <Input label="Commande" class="mono-in" bind:value={command} placeholder="npx" maxlength={512} required />
      <Textarea label="Arguments, un par ligne" mono rows={3} bind:value={args} placeholder={'-y\n@modelcontextprotocol/server-memory'} />
      <Input label="Secrets transmis" class="mono-in" bind:value={envVars} placeholder="GITHUB_TOKEN, AUTRE_CLE" hint="Noms de secrets du coffre, séparés par des virgules." />
    {/if}
    <div class="full actions">
      <Button type="submit" variant="primary" disabled={!name.trim() || (kind === 'url' ? !url.trim() : !command.trim())}>
        {editing ? 'Enregistrer' : 'Ajouter'}
      </Button>
      {#if editing}<Button variant="ghost" onclick={reset}>Annuler</Button>{/if}
    </div>
  </form>
  <p class="hint">
    Une commande tourne dans la sandbox de la session (Node, <code>npx</code> et <code>uvx</code> y sont), avec un
    environnement réduit : seuls les secrets nommés ici lui sont transmis. Le premier démarrage peut prendre jusqu’à
    une minute, le temps de télécharger le paquet. Les outils sont approuvés d’office, comme ceux d’EngineX.
  </p>
  <p class="hint">
    Une sandbox déjà démarrée garde sa liste : un ajout ou une modification compte au démarrage suivant (une nouvelle
    session, ou après 10 minutes sans activité). Les sessions du Tester n’ont pas ces serveurs.
  </p>
</Section>

<Section title="Serveurs enregistrés" text="Un serveur coupé n’est pas donné aux nouvelles sandboxes.">
  {#if servers.length}
    <ul class="rows" aria-label="Serveurs MCP">
      {#each servers as s (s.id)}
        <li>
          <Switch checked={s.enabled} onchange={(on) => toggle(s, on)}><span class="sr-only">Activer {s.name}</span></Switch>
          <div class="rmain">
            <span class="mono rname">{s.name}</span>
            <span class="mono rmeta">{summary(s)}</span>
            {#if missing(s).length}
              <span class="warn">Absent du coffre : {missing(s).join(', ')}</span>
            {/if}
            {#if s.last?.status === 'ready'}
              <span class="rmeta">Prêt en {seconds(s.last.ms)} au dernier démarrage</span>
            {:else if s.last}
              <span class="warn">{trouble(s.last)}</span>
            {/if}
          </div>
          <Badge>{s.url ? 'HTTP' : 'Commande'}</Badge>
          <Button variant="ghost" icon={Pencil} label="Modifier {s.name}" onclick={() => edit(s)} />
          <Button variant="ghost" icon={Trash2} label="Supprimer {s.name}" onclick={() => remove(s)} />
        </li>
      {/each}
    </ul>
  {:else}
    <EmptyState icon={Blocks} title="Aucun serveur MCP" text="EX n’a que les outils d’EngineX (mémoire, navigateur, agents…)." />
  {/if}
</Section>

<style>
  .err { display: flex; flex-direction: column; gap: var(--s2); padding: var(--s4) var(--s6) 0; }
  .hint { margin: 0; color: var(--muted); font-size: var(--fs-sm); line-height: 1.5; }
  .form { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--s4); }
  .form :global(.mono-in input) { font-family: var(--mono); }
  .full { grid-column: 1 / -1; }
  .actions { display: flex; gap: var(--s2); }
  .rows { list-style: none; margin: 0; padding: 0; border-top: 1px solid var(--line); }
  .rows li { display: flex; align-items: center; gap: var(--s3); padding: var(--s2) 0; border-bottom: 1px solid var(--line); }
  .rmain { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
  .rname { font-weight: 600; overflow-wrap: anywhere; }
  .rmeta { color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .warn { color: var(--warn); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  @media (max-width: 767px) {
    .err { padding: var(--s4) var(--s4) 0; }
    .form { grid-template-columns: minmax(0, 1fr); }
    .form :global(.box), .form :global(.sel), .form :global(.btn) { height: var(--touch); }
    .rows li { flex-wrap: wrap; justify-content: flex-end; }
    .rmain { flex-basis: calc(100% - 4rem); }
    .rows :global(.btn) { width: var(--touch); height: var(--touch); }
  }
</style>
