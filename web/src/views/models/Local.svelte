<script lang="ts">
  import { int, octets } from '../../lib/ui/format';
  import { onDestroy } from 'svelte';
  import HardDrive from '@lucide/svelte/icons/hard-drive';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import FolderInput from '@lucide/svelte/icons/folder-input';
  import Menu from '../../lib/ui/Menu.svelte';
  import type { MenuItem } from '../../lib/ui/types';
  import { poll } from '../../lib/poll';
  import Stores from './Stores.svelte';
  import Button from '../../lib/ui/Button.svelte';
  import Badge from '../../lib/ui/Badge.svelte';
  import EmptyState from '../../lib/ui/EmptyState.svelte';
  import { confirmDialog, promptDialog } from '../../lib/ui/dialog.svelte';
  import { toast } from '../../lib/ui/toast.svelte';
  import Note from '../settings/Note.svelte';
  import {
    isDflash, models, newPreset, deleteModel, moveModel, stores, message, type LocalModel, type Stores as StoresInfo,
  } from '../../lib/api';

  let list = $state<LocalModel[]>([]);
  let info = $state<StoresInfo | null>(null);
  let loaded = $state(false);
  let error = $state('');
  let menuOpen = $state(false);
  let menuAnchor = $state<HTMLElement | undefined>();
  let menuItems = $state<MenuItem[]>([]);

  async function load() {
    try {
      [list, info] = await Promise.all([models(), stores()]);
      error = '';
    } catch (e) {
      error = message(e);
    } finally {
      loaded = true;
    }
  }

  // Les poids de QEngine tiennent en plusieurs fichiers : leur dépôt les nomme mieux que le premier.
  const native = (m: LocalModel) => !/\.gguf$/i.test(m.file);
  const title = (m: LocalModel) => (native(m) && m.repo.split('/').pop()) || m.file;

  async function create(m: LocalModel) {
    const name = await promptDialog('Nom du preset', {title:'Nouveau preset', value:title(m).split('/').pop()?.replace(/\.gguf$/i,'') ?? '', confirm:'Créer', maxlength:120});
    if (!name) return;
    try {
      const result = await newPreset(m.id,name);
      location.hash = 'presets/' + result.id;
    } catch(e) { error = message(e); }
  }

  async function remove(m: LocalModel) {
    const n = m.presets.length;
    const ok = await confirmDialog(`Supprimer ${title(m)} ?${n ? ` Supprime aussi ${n} preset${n > 1 ? 's' : ''}.` : ''}`, {
      title: 'Supprimer le modèle',
      confirm: 'Supprimer',
      danger: true,
    });
    if (!ok) return;
    try {
      await deleteModel(m.id);
      toast(`${title(m)} supprimé.`, 'ok');
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  const storeName = (id: string) => info?.stores.find((s) => s.id === id)?.name ?? id;

  function openMove(m: LocalModel, ev: MouseEvent) {
    menuAnchor = ev.currentTarget as HTMLElement;
    menuItems = (info?.stores ?? [])
      .filter((s) => s.id !== m.store)
      .map((s) => ({
        label: `Vers ${s.name}${s.free_bytes != null ? ` (${octets(s.free_bytes)} libres)` : ''}`,
        disabled: !s.writable || (s.free_bytes != null && s.free_bytes < m.size_bytes),
        onclick: () => move(m, s.id),
      }));
    menuOpen = true;
  }

  async function move(m: LocalModel, to: string) {
    const ok = await confirmDialog(
      `Copier ${title(m)} (${octets(m.size_bytes)}) vers ${storeName(to)} ? La copie est vérifiée (sha256), puis l’original est supprimé.`,
      { title: 'Déplacer le modèle', confirm: 'Déplacer' },
    );
    if (!ok) return;
    try {
      await moveModel(m.id, to);
      await load();
    } catch (e) {
      error = message(e);
    }
  }

  // Plus souvent pendant un déplacement (progression).
  let fast = $derived(!!info?.job);
  let stop: () => void = () => {};
  $effect(() => {
    stop();
    stop = poll(load, fast ? 1000 : 5000);
  });
  onDestroy(() => stop());
</script>

<div class="loc">
  {#if error}<Note tone="danger">{error}</Note>{/if}
  {#if info}<Stores {info} models={list} reload={load} />{/if}
  {#if loaded && list.length === 0}
    <EmptyState icon={HardDrive} title="Aucun modèle local" text="Les modèles téléchargés depuis Hugging Face apparaissent ici.">
      {#snippet action()}<Button href="#models/search">Chercher un modèle</Button>{/snippet}
    </EmptyState>
  {/if}

  {#if list.length}
    <table class="tbl">
      <thead>
        <tr><th>Modèle</th><th>Emplacement</th><th>Architecture</th><th class="r">Taille</th><th class="r">Contexte max</th><th>Vision</th><th><span class="sr-only">Actions</span></th></tr>
      </thead>
      <tbody>
        {#each list as m (m.id)}
          <tr>
            <td>
              <div class="name">
                <strong>{m.repo}</strong>
                {#if m.mtp_file}<span><Badge>Brouillon MTP</Badge></span>{:else if isDflash(m.meta)}<span><Badge>Brouillon DFlash</Badge></span>{/if}
                <span class="file">{m.presets.length} preset{m.presets.length > 1 ? 's' : ''} · {#if m.file === 'base.safetensors'}QEngine KF4 ({m.shards.length} fichiers){:else if native(m)}QEngine, poids d’origine{:else}{m.file}{m.shards.length > 1 ? ` (${m.shards.length} tranches)` : ''}{/if}</span>
              </div>
            </td>
            <td data-l="Emplacement">
              <span class="where">{storeName(m.store)}{#if m.moving}<Badge tone="warn">déplacement</Badge>{:else if !m.available}<Badge tone="danger" title="Disque non monté ou fichier manquant">absent</Badge>{/if}</span>
            </td>
            <td class="mono" data-l="Architecture">{m.meta.arch}</td>
            <td class="r num" data-l="Taille">{octets(m.size_bytes)}</td>
            <td class="r num" data-l="Contexte max">{m.meta.context_length != null ? int(m.meta.context_length) : '?'}</td>
            <td data-l="Vision">{#if m.mmproj}<Badge tone="ok">oui</Badge>{:else}<span class="faint">non</span>{/if}</td>
            <td class="act">
              {#if !m.mtp_file && !isDflash(m.meta)}
                <Button disabled={m.moving || !m.available} onclick={() => create(m)}>Nouveau preset</Button>
              {/if}
              {#if (info?.stores.length ?? 0) > 1}
                <Button variant="ghost" icon={FolderInput} label="Déplacer {title(m)}" disabled={m.moving || !m.available || !!info?.job}
                  onclick={(ev) => openMove(m, ev)} />
              {/if}
              <Button variant="ghost" icon={Trash2} label="Supprimer {title(m)}" disabled={m.moving} onclick={() => remove(m)} />
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  {/if}
  <Menu side="bottom-end" bind:open={menuOpen} anchor={menuAnchor} items={menuItems} label="Déplacer vers" />
</div>

<style>
  .loc { display: flex; flex-direction: column; gap: var(--s6); padding: var(--s6); max-width: 1100px; }
  .tbl { width: 100%; border-collapse: collapse; font-size: var(--fs-sm); }
  .tbl th { text-align: left; font-weight: 400; color: var(--muted); padding: 0 var(--s4) var(--s2) 0; border-bottom: 1px solid var(--line); white-space: nowrap; }
  .tbl td { padding: var(--s3) var(--s4) var(--s3) 0; border-bottom: 1px solid var(--line); vertical-align: middle; }
  .tbl tbody tr:hover { background: none; }
  .r { text-align: right !important; }
  .name { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
  .name strong { font-size: var(--fs-md); font-weight: 600; overflow-wrap: anywhere; }
  .file { color: var(--muted); font-family: var(--mono); overflow-wrap: anywhere; }
  .act { width: 1%; white-space: nowrap; padding-right: 0 !important; }
  .where { display: inline-flex; align-items: center; gap: var(--s2); white-space: nowrap; }
  .faint { color: var(--faint); }

  @media (max-width: 767px) {
    .loc { padding: var(--s4); }
    .tbl thead { display: none; }
    .tbl, .tbl tbody, .tbl tr, .tbl td { display: block; width: auto; }
    .tbl tr { position: relative; padding: var(--s3) 0; border-bottom: 1px solid var(--line); }
    .tbl td { border: 0; padding: 2px calc(var(--touch) * 2 + var(--s2)) 2px 0; text-align: left !important; }
    .tbl td[data-l] { display: flex; justify-content: space-between; gap: var(--s3); color: var(--text); }
    .tbl td[data-l]::before { content: attr(data-l); color: var(--muted); }
    .act { position: absolute; top: var(--s2); right: 0; padding: 0 !important; }
    .act :global(.btn) { width: var(--touch); height: var(--touch); }
  }
</style>
