<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { authState, login, message } from '../lib/api';
  import { Button, Input } from '../lib/ui';
  import Logo from './shell/Logo.svelte';

  let { done }: { done: () => void } = $props();
  let password = $state('');
  let error = $state('');
  let busy = $state(false);
  let ref = $state<HTMLInputElement>();
  let recovery = $state(false);
  let title = $state<HTMLHeadingElement>();

  async function switchView(show: boolean) {
    password = '';
    error = '';
    recovery = show;
    await tick();
    (show ? title : ref)?.focus();
  }

  async function checkReset() {
    busy = true;
    error = '';
    try {
      const state = await authState();
      if (state.setup_required || state.authenticated) done();
      else error = 'Le mot de passe est toujours actif. Vérifiez le résultat de la commande dans le terminal.';
    } catch (err) {
      error = message(err);
    } finally {
      busy = false;
    }
  }

  onMount(() => ref?.focus());

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    error = '';
    busy = true;
    try {
      await login(password);
      done();
    } catch (err) {
      error = message(err);
      ref?.select();
    } finally {
      busy = false;
    }
  }
</script>

<main class="gate">
  <div class="col" class:recovery>
    <div class="brand"><Logo size={32} /><span class="name">EngineX</span><span class="what">Atelier de code local</span></div>
    {#if recovery}
      <section class="box" aria-labelledby="recover-title">
        <h1 id="recover-title" tabindex="-1" bind:this={title}>Réinitialiser le mot de passe</h1>
        <p>Cette opération déconnecte tous les navigateurs. Vos projets et vos conversations sont conservés.</p>
        <div class="step">
          <p>Dans le terminal de l’hôte Docker, lancez cette commande. Sur Unraid, ouvrez le terminal depuis le tableau de bord.</p>
          <code>docker exec enginex enginex reset-password</code>
        </div>
        <p>Une fois la commande terminée, continuez ici pour choisir votre nouveau mot de passe.</p>
        {#if error}<p class="error" role="alert">{error}</p>{/if}
        <Button variant="primary" size="lg" full {busy} onclick={checkReset}>Continuer</Button>
        <Button variant="ghost" full disabled={busy} onclick={() => switchView(false)}>Retour à la connexion</Button>
      </section>
    {:else}
      <form class="box" onsubmit={submit}>
        <Input
          label="Mot de passe"
          type="password"
          size="lg"
          bind:value={password}
          bind:ref
          autocomplete="current-password"
          required
          error={error || undefined}
        />
        <Button variant="primary" size="lg" type="submit" full busy={busy}>{busy ? 'Connexion…' : 'Se connecter'}</Button>
        <Button variant="ghost" full disabled={busy} onclick={() => switchView(true)}>Mot de passe oublié ?</Button>
      </form>
    {/if}
  </div>
</main>

<style>
  .gate {
    min-height: 100dvh;
    display: grid;
    place-items: center;
    padding: var(--s6) calc(var(--s4) + var(--safe-right)) var(--s6) calc(var(--s4) + var(--safe-left));
    background: var(--panel);
  }
  .col { width: min(380px, 100%); display: flex; flex-direction: column; gap: var(--s6); }
  .col.recovery { width: min(460px, 100%); min-width: 0; }
  .recovery h1 { margin: 0; font-size: var(--fs-lg); font-weight: 600; }
  .recovery p { margin: 0; font-size: var(--fs-sm); line-height: 1.55; }
  .step { display: grid; gap: var(--s2); min-width: 0; }
  .step code { background: var(--panel); border: 1px solid var(--line); border-radius: var(--r); padding: var(--s3); font: var(--fs-sm)/1.6 var(--mono); overflow-wrap: anywhere; user-select: all; }
  .brand { display: flex; align-items: center; gap: var(--s3); color: var(--accent); }
  .name { color: var(--text); font-size: var(--fs-xl); font-weight: 600; letter-spacing: -0.01em; }
  .what { margin-left: auto; color: var(--muted); font-size: var(--fs-sm); }
  .box { display: flex; flex-direction: column; gap: var(--s5); padding: var(--s6); background: var(--bg); border: 1px solid var(--line); border-radius: var(--r); }
  .box :global(.l) { color: var(--text); font-size: var(--fs-md); }
  .box :global(.err) { font-size: var(--fs-sm); }
  @media (max-width: 767px) {
    .gate { place-items: start center; padding-top: max(15vh, var(--s8)); }
    .box { padding: var(--s5) var(--s4); }
  }
</style>
