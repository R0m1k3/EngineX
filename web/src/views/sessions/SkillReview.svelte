<script lang="ts">
  // Corps de la carte d'accord « EX veut enregistrer des compétences » : ce qui change, fichier par fichier,
  // et le poids du bloc « toujours actives ». Tout le texte vient du modèle : affiché comme texte, jamais en HTML.
  import type { SkillAlways, SkillReviewItem } from '../../lib/api';
  import Badge from '../../lib/ui/Badge.svelte';

  let {
    skills,
    always = [],
    total = 0,
    max = 0,
  }: { skills: SkillReviewItem[]; always?: SkillAlways[]; total?: number; max?: number } = $props();

  const kio = (n: number) => `${(n / 1024).toFixed(1).replace('.', ',')} Kio`;
  const tokens = (n: number) => Math.round(n / 4).toLocaleString('fr-FR');
  const STATUS = { new: 'Nouvelle', modified: 'Modifiée', unchanged: 'Inchangée' } as const;
  const CHANGE = { new: 'nouveau', modified: 'modifié', removed: 'supprimé', unchanged: 'inchangé' } as const;
  const open = $derived(skills.reduce((n, s) => n + s.files.length, 0) <= 3);

  // Diff sans en-tête de fichier (`stage::review`) : `+++` ou `---` est une vraie ligne ajoutée ou supprimée.
  function lineClass(l: string): string {
    if (l.startsWith('@@')) return 'hunk';
    if (l.startsWith('+')) return 'add';
    if (l.startsWith('-')) return 'del';
    return '';
  }
  const lines = (t: string) => t.replace(/\n$/, '').split('\n');
  const left = $derived(always.filter((a) => !a.included));
</script>

<div class="review">
  {#each skills as s (s.name)}
    <section class="skill" aria-label="Compétence {s.name}">
      <header>
        <span class="name">{s.name}</span>
        <Badge tone={s.status === 'new' ? 'ok' : s.status === 'modified' ? 'warn' : 'neutral'}>{STATUS[s.status]}</Badge>
        {#if s.scripts.length}
          <Badge tone="danger" title="Fichiers que le modèle pourra exécuter : {s.scripts.join(', ')}">Script</Badge>
        {/if}
        <span class="meta">SKILL.md {kio(s.skill_md_bytes)}</span>
      </header>
      {#if s.scripts.length}
        <p class="note">À relire avec soin, ces fichiers pourront être exécutés : <span class="mono">{s.scripts.join(', ')}</span></p>
      {/if}
      <div class="files">
        {#each s.files as f (f.path)}
          <details open={open && f.change !== 'unchanged'}>
            <summary>
              <span class="path mono">{f.path}</span>
              {#if f.script}<Badge tone="danger">Script</Badge>{/if}
              <span class="chg {f.change}">{CHANGE[f.change]}</span>
              <span class="meta">{kio(f.bytes)}</span>
            </summary>
            {#if f.diff != null}
              <pre class="code">{#each lines(f.diff) as l, i (i)}<span class="ln {lineClass(l)}">{l || ' '}</span>{/each}</pre>
            {:else if f.text != null}
              <pre class="code">{#each lines(f.text) as l, i (i)}<span class="ln">{l || ' '}</span>{/each}</pre>
            {/if}
          </details>
        {/each}
      </div>
      {#if s.ignored.length}<p class="note">Ignorés : <span class="mono">{s.ignored.join(', ')}</span></p>{/if}
    </section>
  {/each}

  {#if always.length}
    <section class="always" aria-label="Toujours actives">
      <p class="ahead">Toujours actives : {kio(total)} sur {kio(max)} (≈ {tokens(total)} jetons à chaque appel)</p>
      <ul>
        {#each always as a (a.name)}
          <li><span class="mono">{a.name}</span><span class="meta">SKILL.md {kio(a.bytes)} · ≈ {tokens(a.bytes)} jetons</span>{#if !a.included}<Badge tone="warn">hors plafond</Badge>{/if}</li>
        {/each}
      </ul>
      {#if left.length}
        <p class="warn">Au-delà du plafond : {left.map((a) => a.name).join(', ')} n’entre pas dans le bloc. La compétence reste disponible, mais EX ne la reçoit pas à chaque appel.</p>
      {/if}
    </section>
  {/if}
</div>

<style>
  .review { display: flex; flex-direction: column; gap: var(--s3); max-height: 50vh; overflow-y: auto; overscroll-behavior: contain; }
  .skill, .always { border: 1px solid var(--line-strong); border-radius: var(--r); background: var(--bg); padding: var(--s3); display: flex; flex-direction: column; gap: var(--s2); }
  header { display: flex; align-items: center; gap: var(--s2); flex-wrap: wrap; }
  .name { font-family: var(--mono); font-weight: 600; overflow-wrap: anywhere; }
  .meta { color: var(--muted); font-size: var(--fs-sm); font-variant-numeric: tabular-nums; }
  header .meta { margin-left: auto; }
  .note, .warn { margin: 0; font-size: var(--fs-sm); color: var(--muted); overflow-wrap: anywhere; }
  .warn { color: var(--warn); }
  .mono { font-family: var(--mono); }
  .files { display: flex; flex-direction: column; gap: var(--s1); }
  details { border: 1px solid var(--line); border-radius: var(--r); }
  summary { display: flex; align-items: center; gap: var(--s2); padding: var(--s1) var(--s2); min-height: 32px; cursor: pointer; flex-wrap: wrap; }
  summary:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  .path { font-size: var(--fs-code); overflow-wrap: anywhere; flex: 1; min-width: 0; }
  .chg { font-size: var(--fs-sm); color: var(--muted); }
  .chg.new { color: var(--accent); }
  .chg.removed { color: var(--danger); }
  .chg.modified { color: var(--warn); }
  .code { margin: 0; padding: var(--s2) 0; border-top: 1px solid var(--line); font-family: var(--mono); font-size: var(--fs-code); line-height: 1.55; overflow-x: auto; background: var(--panel); border-radius: 0 0 var(--r) var(--r); }
  .ln { display: block; padding: 0 var(--s3); white-space: pre; width: max-content; min-width: 100%; box-sizing: border-box; }
  .ln.add { background: var(--accent-soft); color: var(--accent); }
  .ln.del { background: var(--danger-soft); color: var(--danger); }
  .ln.hunk { color: var(--faint); }
  .ahead { margin: 0; font-weight: 600; font-variant-numeric: tabular-nums; }
  ul { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: var(--s1); }
  li { display: flex; align-items: center; gap: var(--s2); flex-wrap: wrap; }
</style>
