<script lang="ts">
  import Archive from '@lucide/svelte/icons/archive';
  import { octets, stamp } from '../../lib/ui/format';
  import Button from '../../lib/ui/Button.svelte';
  import EmptyState from '../../lib/ui/EmptyState.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import Section from './Section.svelte';
  import Note from './Note.svelte';
  import Snip from './Snip.svelte';
  import { backups, backupNow, message, type Backups } from '../../lib/api';

  let b = $state<Backups | null>(null);
  let error = $state('');
  let working = $state(false);

  async function load() {
    try {
      b = await backups();
      error = b.last_error ?? '';
    } catch (e) {
      error = message(e);
    }
  }

  async function now() {
    working = true;
    error = '';
    try {
      b = await backupNow();
      toast('Sauvegarde faite.', 'ok');
    } catch (e) {
      error = message(e);
    }
    working = false;
  }

  const commands = $derived(
    [
      'docker stop enginex',
      'docker pull ghcr.io/r0m1k3/enginex:latest',
      `docker run --rm --volumes-from enginex ghcr.io/r0m1k3/enginex:latest restore ${b?.dir ?? '/backups'}/${b?.items[0]?.name ?? 'enginex-AAAA-MM-JJ.tar.gz'}`,
      'docker start enginex',
    ].join('\n'),
  );

  load();
</script>

{#if error}<div class="err"><Note tone="danger">Sauvegarde : {error}</Note></div>{/if}

{#if b}
  <Section
    title="Sauvegarde quotidienne"
    text="Conversations, réglages, coffre avec sa clé, mémoire, compétences et tâches. Les fichiers des projets et les modèles n’y sont pas."
  >
    {#if b.problem}
      <Note>Le dossier monté ne peut pas être écrit ({b.problem}). Les sauvegardes vont dans les données d’EngineX en attendant.</Note>
    {:else if !b.outside}
      <Note>
        Les sauvegardes sont sur le même disque que les données : elles ne protègent pas d’une panne de ce disque. Pour les
        mettre ailleurs, montez un dossier d’un autre disque sur <code>/backups</code> dans la stack.
      </Note>
    {/if}
    <p class="hint">
      Une par jour dans <code>{b.dir}</code>, les {b.kept} dernières sont gardées. Chacune contient vos secrets et la clé qui
      les ouvre : traitez-la comme un mot de passe.
    </p>
    <div class="now"><Button variant="primary" icon={Archive} onclick={now} busy={working}>Sauvegarder maintenant</Button></div>
    {#if b.items.length}
      <ul class="rows" aria-label="Sauvegardes">
        {#each b.items as i (i.name)}
          <li>
            <span class="mono name">{i.name}</span>
            <span class="meta num">{stamp(i.at)}</span>
            <span class="meta num size">{octets(i.bytes)}</span>
          </li>
        {/each}
      </ul>
    {:else}
      <EmptyState icon={Archive} title="Aucune sauvegarde" text="La première se fait seule quelques minutes après le démarrage." />
    {/if}
  </Section>

  <Section title="Remettre une sauvegarde en place" text="À lancer dans le terminal de la machine qui héberge EngineX.">
    <Snip title="shell" text={commands} />
    <p class="hint">
      Les données d’avant ne sont pas effacées : la commande les met de côté dans <code>/data</code> et donne le nom du
      dossier.
    </p>
  </Section>
{/if}

<style>
  .err { padding: var(--s4) var(--s6) 0; }
  .hint { margin: 0; color: var(--muted); font-size: var(--fs-sm); line-height: 1.5; }
  .rows { list-style: none; margin: 0; padding: 0; border-top: 1px solid var(--line); }
  .rows li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s4); padding: var(--s2) 0; border-bottom: 1px solid var(--line); }
  .name { flex: 1 1 240px; min-width: 0; font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .meta { color: var(--muted); font-size: var(--fs-sm); }
  .size { min-width: 64px; text-align: right; }
  @media (max-width: 767px) {
    .err { padding: var(--s4) var(--s4) 0; }
    .now :global(.btn) { height: var(--touch); }
  }
</style>
