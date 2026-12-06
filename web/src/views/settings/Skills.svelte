<script lang="ts">
  import Plus from '@lucide/svelte/icons/plus';
  import Pencil from '@lucide/svelte/icons/pencil';
  import Button from '../../lib/ui/Button.svelte';
  import Input from '../../lib/ui/Input.svelte';
  import Switch from '../../lib/ui/Switch.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import Dialog from '../../lib/ui/Dialog.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import Section from './Section.svelte';
  import Note from './Note.svelte';
  import History from '@lucide/svelte/icons/history';
  import { confirmDialog } from '../../lib/ui';
  import {
    skills, skill, saveSkill, enableSkill, setSkillAlways, skillVersions, skillVersion, restoreSkill, message,
    type Skill, type SkillVersion,
  } from '../../lib/api';

  let list = $state<Skill[]>([]);
  let editing = $state<{ name: string; content: string; isNew: boolean } | null>(null);
  let error = $state('');
  let alwaysBytes = $state(0);
  let alwaysMax = $state(8192);
  const kio = (n: number) => `${(n / 1024).toFixed(1).replace('.', ',')} Kio`;

  async function toggleAlways(s: Skill) {
    error = '';
    try {
      await setSkillAlways(s.name, !s.always);
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  // Historique : versions d'une compétence, aperçu de SKILL.md, retour à une version.
  let hist = $state<{ name: string; versions: SkillVersion[]; picked: number | null; preview: string } | null>(null);
  const when = (id: number) => new Date(id).toLocaleString('fr-FR');

  async function openHistory(name: string) {
    error = '';
    try {
      hist = { name, versions: await skillVersions(name), picked: null, preview: '' };
    } catch (e) {
      error = message(e);
    }
  }
  async function pick(id: number) {
    if (!hist) return;
    try {
      const v = await skillVersion(hist.name, id);
      hist.picked = id;
      hist.preview = v.files['SKILL.md'] ?? '(pas de SKILL.md dans cette version)';
    } catch (e) {
      error = message(e);
    }
  }
  async function restore() {
    if (!hist || hist.picked == null) return;
    const { name, picked } = hist;
    const ok = await confirmDialog(`Revenir à la version du ${when(picked)} ? La version actuelle est gardée dans l’historique.`, {
      title: `Revenir à une version de ${name}`,
      confirm: 'Revenir à cette version',
    });
    if (!ok) return;
    try {
      await restoreSkill(name, picked);
      toast(`${name} : version du ${when(picked)} rétablie.`, 'ok');
      hist = null;
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  const TEMPLATE = (n: string) => `---\nname: ${n}\ndescription: Quand et pourquoi utiliser cette skill.\n---\n\n# ${n}\n\n`;

  async function load() {
    try {
      const r = await skills();
      list = r.skills;
      alwaysBytes = r.always_bytes;
      alwaysMax = r.always_max;
    } catch (e) {
      error = message(e);
    }
  }

  async function edit(name: string) {
    error = '';
    try {
      const s = await skill(name);
      editing = { name, content: s.content, isNew: false };
    } catch (e) {
      error = message(e);
    }
  }

  // Nom demandé dans une modale (remplace prompt()).
  let askOpen = $state(false);
  let newName = $state('');
  function create() {
    newName = '';
    askOpen = true;
  }
  function submitNew(e: SubmitEvent) {
    e.preventDefault();
    const name = newName.trim();
    askOpen = false;
    if (!name) return;
    editing = { name, content: TEMPLATE(name), isNew: true };
  }

  async function save() {
    if (!editing) return;
    error = '';
    try {
      await saveSkill(editing.name, editing.content);
      toast(`Skill ${editing.name} enregistrée : elle vaut pour les sandboxes démarrées ensuite.`, 'ok');
      editing = null;
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  async function toggle(s: Skill) {
    error = '';
    try {
      await enableSkill(s.name, !s.enabled);
      toast('Changement pris en compte au prochain démarrage de sandbox.', 'ok');
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  load();
</script>

{#if error}<div class="err"><Note tone="danger">{error}</Note></div>{/if}

<Section title="Skills" text="Un fichier SKILL.md que EX lit quand la tâche s’y prête. Copiées dans chaque sandbox à son démarrage.">
  {#snippet aside()}
    <div class="new"><Button variant="primary" icon={Plus} onclick={create}>Nouvelle skill</Button></div>
  {/snippet}
  <p class="always-total" class:full={alwaysBytes >= alwaysMax}>Toujours actives : {kio(alwaysBytes)} sur {kio(alwaysMax)} (≈ {Math.round(alwaysBytes / 4).toLocaleString('fr-FR')} jetons à chaque appel)</p>
  <p class="hint">EX reçoit le nom et la description de chaque skill active. Un changement vaut pour les sandboxes démarrées ensuite.</p>
  <ul class="rows" aria-label="Skills">
    {#each list as s (s.name)}
      <li>
        <div class="rmain">
          <span class="rname"><span class="mono">{s.name}</span>{#if s.shipped}<Badge>livrée</Badge>{/if}{#if s.always && !s.always_included}<Badge tone="warn" title="Le plafond du bloc est atteint : cette compétence reste disponible, mais n’est pas ajoutée à chaque appel.">hors plafond</Badge>{/if}</span>
          {#if s.valid}<span class="rdesc">{s.description}</span>{:else}<span class="rdesc bad">SKILL.md invalide : non installée</span>{/if}
        </div>
        <div class="ract">
          <Switch checked={s.always} disabled={!s.enabled} onchange={() => toggleAlways(s)} label="Toujours active" />
          <Switch checked={s.enabled} onchange={() => toggle(s)} label="Active" />
          <Button variant="ghost" icon={History} label="Historique de {s.name}" onclick={() => openHistory(s.name)} />
          <Button variant="ghost" icon={Pencil} label="Modifier {s.name}" onclick={() => edit(s.name)} />
        </div>
      </li>
    {/each}
  </ul>
</Section>

{#if hist}
  <Section title="Historique de {hist.name}" text="Les 20 dernières versions, récentes d’abord. Revenir à une version en garde une copie de l’actuelle.">
    {#if hist.versions.length === 0}
      <p class="hint">Aucune version enregistrée.</p>
    {:else}
      <div class="hist">
        <ul class="vers" aria-label="Versions">
          {#each hist.versions as v (v.id)}
            <li>
              <button type="button" class:sel={hist.picked === v.id} aria-pressed={hist.picked === v.id} onclick={() => pick(v.id)}>
                <span class="vdate">{when(v.id)}</span>
                <span class="vmeta">{v.author} · {v.files} fichier{v.files > 1 ? 's' : ''} · {kio(v.bytes)}</span>
              </button>
            </li>
          {/each}
        </ul>
        <div class="prev">
          {#if hist.picked != null}
            <p class="ename mono">SKILL.md · {when(hist.picked)}</p>
            <pre class="pv">{hist.preview}</pre>
            <div class="acts"><Button variant="primary" onclick={restore}>Revenir à cette version</Button></div>
          {:else}
            <p class="hint">Choisissez une version pour voir son SKILL.md.</p>
          {/if}
        </div>
      </div>
    {/if}
    <div class="acts"><Button variant="ghost" onclick={() => (hist = null)}>Fermer</Button></div>
  </Section>
{/if}

{#if editing}
  <Section title={editing.isNew ? 'Nouvelle skill' : 'Modifier la skill'} text="En tête, le bloc --- avec le nom et une description sur une ligne. 64 Kio au plus.">
    <p class="ename mono">{editing.name}/SKILL.md</p>
    <textarea class="code" bind:value={editing.content} rows="22" spellcheck="false" aria-label="Contenu de SKILL.md"></textarea>
    <div class="acts">
      <Button variant="primary" onclick={save}>Enregistrer</Button>
      <Button variant="ghost" onclick={() => (editing = null)}>Annuler</Button>
    </div>
  </Section>
{/if}

<Dialog bind:open={askOpen} title="Nouvelle skill" width="420px">
  <form id="skill-form" onsubmit={submitNew}>
    <Input label="Nom de la skill" hint="Minuscules, chiffres et tirets" class="mono-in" bind:value={newName} required />
  </form>
  {#snippet actions()}
    <Button onclick={() => (askOpen = false)}>Annuler</Button>
    <Button variant="primary" type="submit" form="skill-form" disabled={!newName.trim()}>Créer</Button>
  {/snippet}
</Dialog>

<style>
  .err { padding: var(--s4) var(--s6) 0; }
  .always-total { margin: 0 0 var(--s2); font-weight: 600; font-variant-numeric: tabular-nums; }
  .always-total.full { color: var(--warn); }
  .hist { display: grid; grid-template-columns: minmax(220px, 300px) 1fr; gap: var(--s4); }
  .vers { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: var(--s1); max-height: 50vh; overflow-y: auto; }
  .vers button { width: 100%; text-align: left; display: flex; flex-direction: column; align-items: flex-start; justify-content: flex-start; gap: 2px; padding: var(--s2) var(--s3); border: 1px solid var(--line); border-radius: var(--r); background: transparent; color: var(--text); cursor: pointer; font: inherit; }
  .vers button:hover { background: var(--panel); }
  .vers button.sel { border-color: var(--accent); background: var(--accent-soft); }
  .vers button:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
  .vdate { font-variant-numeric: tabular-nums; }
  .vmeta { color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .prev { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .pv { margin: 0; padding: var(--s3); background: var(--panel); border: 1px solid var(--line); border-radius: var(--r); font-family: var(--mono); font-size: var(--fs-code); line-height: 1.55; max-height: 40vh; overflow: auto; white-space: pre-wrap; overflow-wrap: anywhere; }
  .hint { margin: 0; color: var(--muted); font-size: var(--fs-sm); }
  .new { margin-top: var(--s4); }
  .rows { list-style: none; margin: 0; padding: 0; border-top: 1px solid var(--line); }
  .rows li { display: flex; align-items: center; gap: var(--s4); padding: var(--s3) 0; border-bottom: 1px solid var(--line); }
  .rmain { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: var(--s1); }
  .rname { display: flex; align-items: center; gap: var(--s2); font-weight: 600; }
  .rdesc { color: var(--muted); font-size: var(--fs-sm); line-height: 1.5; }
  .bad { color: var(--danger); }
  .ract { display: flex; align-items: center; gap: var(--s4); flex: none; }
  .ename { margin: 0; color: var(--muted); }
  .code {
    width: 100%;
    box-sizing: border-box;
    padding: var(--s3);
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--line-strong);
    border-radius: var(--r);
    font-family: var(--mono);
    font-size: var(--fs-code);
    line-height: 1.6;
    resize: vertical;
    tab-size: 2;
  }
  .code:focus-visible { outline: 1px solid var(--accent); border-color: var(--accent); }
  .acts { display: flex; gap: var(--s2); }
  :global(#skill-form .mono-in input) { font-family: var(--mono); }
  @media (max-width: 767px) {
    .hist { grid-template-columns: 1fr; }
    .vers { max-height: 30vh; }
    .err { padding: var(--s4) var(--s4) 0; }
    .rows li { flex-direction: column; align-items: stretch; gap: var(--s2); }
    .ract { justify-content: space-between; flex-wrap: wrap; }
    .ract :global(.btn), .acts :global(.btn), .new :global(.btn) { height: var(--touch); min-width: var(--touch); }
    .ract :global(.sw) { height: var(--touch); }
  }
</style>
