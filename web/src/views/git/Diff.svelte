<script lang="ts">
  // Diff unifié lu ligne à ligne : en-tête par fichier (collant), blocs @@, numéros de ligne,
  // ajouts et retraits sur fond add/del atténué. Avec `comment`, le numéro d'une ligne ouvre un
  // commentaire ; celui d'une autre l'étend jusqu'à elle.
  import Button from '../../lib/ui/Button.svelte';
  import Textarea from '../../lib/ui/Textarea.svelte';
  import { screen } from '../sessions/phone.svelte';

  let { diff, truncated = false, path, comment }: {
    diff: string;
    truncated?: boolean;
    /** Diff d'un seul fichier, déjà nommé au-dessus. */
    path?: string;
    /** Reçoit le commentaire, précédé du fichier, des lignes et de leur texte. */
    comment?: (text: string) => void;
  } = $props();

  type Line =
    | { t: 'file'; path: string; key: number }
    | { t: 'meta' | 'hunk'; text: string; key: number }
    | { t: 'add' | 'del' | 'ctx'; n: number | ''; text: string; key: number };

  let lines = $derived.by(() => {
    const out: Line[] = [];
    let o = 0;
    let n = 0;
    let code = false;
    diff.split('\n').forEach((l, key) => {
      if (l.startsWith('diff --git')) {
        code = false;
        const m = / b\/(.+)$/.exec(l);
        if (!path) out.push({ t: 'file', path: m ? m[1] : l.slice(11), key });
      } else if (l.startsWith('@@')) {
        code = true;
        const m = /^@@ -(\d+)(?:,\d+)? \+(\d+)/.exec(l);
        if (m) {
          o = Number(m[1]);
          n = Number(m[2]);
        }
        out.push({ t: 'hunk', text: l, key });
      } else if (!code && (l.startsWith('+++') || l.startsWith('---') || l.startsWith('index '))) {
        // Redondant avec l'en-tête du fichier. Plus bas, c'est du code (« -- » en SQL).
      } else if (l[0] === '+') out.push({ t: 'add', n: n++, text: l.slice(1), key });
      else if (l[0] === '-') out.push({ t: 'del', n: o++, text: l.slice(1), key });
      else if (l[0] === ' ') {
        out.push({ t: 'ctx', n, text: l.slice(1), key });
        o++;
        n++;
      } else if (l.trim()) out.push({ t: 'meta', text: l, key });
    });
    return out;
  });

  // Lignes commentées, de la première cliquée à la dernière.
  let from = $state<number | null>(null);
  let to = $state(0);
  let note = $state('');
  let area = $state<HTMLTextAreaElement>();
  const chosen = $derived(
    from === null ? [] : lines.filter((l) => 'n' in l && l.key >= Math.min(from!, to) && l.key <= Math.max(from!, to)),
  ) as Extract<Line, { n: unknown }>[];
  const where = $derived.by(() => {
    const now = chosen.filter((l) => l.t !== 'del');
    const side = now.length ? now : chosen;
    const [a, b] = [side[0]?.n, side.at(-1)?.n];
    const many = a !== b;
    return `ligne${many ? 's' : ''} ${a}${many ? ` à ${b}` : ''}${now.length ? '' : ` (supprimée${many ? 's' : ''})`}`;
  });
  $effect(() => area?.focus());

  let opener: HTMLElement;
  function pick(key: number, button: HTMLElement) {
    to = key;
    from ??= key;
    opener = button;
    area?.focus();
  }
  function close() {
    from = null;
    note = '';
    opener.focus();
  }
  function add() {
    if (!note.trim()) return;
    const MAX = 20;
    const sign = { add: '+', del: '-', ctx: ' ' };
    const code = chosen.slice(0, MAX).map((l) => sign[l.t] + l.text);
    if (chosen.length > MAX) code.push('…');
    // Clôture plus longue que tout accent grave du texte cité.
    const fence = '`'.repeat(Math.max(2, ...code.join('\n').match(/`+/g)?.map((m) => m.length) ?? []) + 1);
    comment?.(`${path}, ${where} :\n${fence}diff\n${code.join('\n')}\n${fence}\n${note.trim()}`);
    close();
  }
  function onKey(e: KeyboardEvent) {
    if (e.key === 'Escape') close();
    // Comme la zone de message : au téléphone, Entrée va à la ligne.
    else if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && !screen.phone) {
      e.preventDefault();
      add();
    }
  }
</script>

{#if diff.trim()}
  <div class="diffv">
    {#each lines as l (l.key)}
      {#if l.t === 'file'}
        <div class="fh"><code class="ell">{l.path}</code></div>
      {:else if l.t === 'hunk'}
        <div class="hunk">{l.text}</div>
      {:else if l.t === 'meta'}
        <div class="meta">{l.text}</div>
      {:else if l.t === 'add' || l.t === 'del' || l.t === 'ctx'}
        <div class="ln {l.t}" class:sel={chosen.includes(l)}>
          {#if comment}<button class="no" aria-label="Commenter la ligne {l.n}{l.t === 'del' ? ' supprimée' : ''}" onclick={(e) => pick(l.key, e.currentTarget)}>{l.n}</button
          >{:else}<span class="no">{l.n}</span>{/if}<span
            class="sg">{l.t === 'add' ? '+' : l.t === 'del' ? '−' : ''}</span><span class="tx">{l.text}</span>
        </div>
        {#if l === chosen.at(-1)}
          <div class="note">
            <Textarea bind:ref={area} bind:value={note} rows={2} onkeydown={onKey} label="Commentaire, {where}"
              hint="Choisissez une autre ligne pour en prendre plusieurs." />
            <div class="acts">
              <Button variant="primary" onclick={add} disabled={!note.trim()}>Ajouter au message</Button>
              <Button onclick={close}>Annuler</Button>
            </div>
          </div>
        {/if}
      {/if}
    {/each}
  </div>
  {#if truncated}<p class="trunc">Diff tronqué (512 Kio).</p>{/if}
{:else}
  <p class="trunc">Pas de diff texte.</p>
{/if}

<style>
  .diffv { font-family: var(--mono); font-size: var(--fs-code); line-height: 1.6; min-width: 0; }
  .fh {
    position: sticky;
    top: 0;
    left: 0;
    z-index: 1;
    display: flex;
    align-items: center;
    height: 36px;
    padding: 0 var(--s4);
    background: var(--panel);
    border-top: 1px solid var(--line);
    border-bottom: 1px solid var(--line);
    font-weight: 600;
    color: var(--text);
  }
  .fh:first-child { border-top: 0; }
  .hunk { padding: 2px var(--s4); color: var(--faint); white-space: pre; }
  .meta { padding: 2px var(--s4); color: var(--faint); font-family: var(--font); font-size: var(--fs-sm); }
  .ln { display: grid; grid-template-columns: 44px 16px max-content; white-space: pre; min-width: 100%; width: max-content; }
  .no { color: var(--faint); text-align: right; padding-right: var(--s2); user-select: none; font-variant-numeric: tabular-nums; }
  .sg { user-select: none; }
  .tx { padding-right: var(--s4); }
  .add { background: var(--add-bg); color: var(--add-fg); }
  .del { background: var(--del-bg); color: var(--del-fg); }
  .add .no, .del .no { color: inherit; }
  button.no { height: auto; min-height: 0; padding: 0 var(--s2) 0 0; border: 0; border-radius: 0; background: none; font: inherit; filter: none; cursor: pointer; }
  .ln:hover > button.no, .sel > button.no { background: var(--accent-fill); color: var(--accent-ink); }
  /* Au doigt, toute la ligne sert de bouton. */
  @media (pointer: coarse) {
    .ln { position: relative; }
    button.no::after { content: ''; position: absolute; inset: 0; }
  }
  .note { padding: var(--s3) var(--s4); font-family: var(--font); font-size: var(--fs-sm); border-block: 1px solid var(--line); background: var(--panel); }
  .note > :global(*) { max-width: 640px; }
  .acts { display: flex; flex-wrap: wrap; gap: var(--s2); margin-top: var(--s2); }
  .trunc { margin: 0; padding: var(--s3) var(--s4); color: var(--faint); font-size: var(--fs-sm); }
</style>
