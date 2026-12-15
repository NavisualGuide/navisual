<script lang="ts">
  // The page at navisualguide.com/try: what the trial is and is not (web-trial-plan.md 3.1),
  // Start, and the download. The steps themselves happen in the floating window (Pip.svelte).
  import { onMount } from 'svelte';
  import { trial, start, openWindow, supported, preload } from './trial.svelte';
  import { t, lang, siteUrl, downloadLabel } from './i18n';
  import { FISH } from './fish';
  import { downloadClick } from './relay';
  import { TRIAL_STEPS, TURNSTILE_SITE_KEY } from './config';

  const ok = supported();
  const isMac = /Mac/i.test(navigator.platform) || /Mac OS X/.test(navigator.userAgent);
  let token: string | null = $state(null);
  let starting = $state(false);
  let widget: HTMLDivElement | undefined = $state();
  const needsCheck = TURNSTILE_SITE_KEY !== '';
  const ready = $derived(!needsCheck || token !== null);

  interface Turnstile {
    render(el: HTMLElement, o: Record<string, unknown>): string;
  }

  onMount(() => {
    document.title = t('pageTitle');
    document.documentElement.lang = lang === 'zh' ? 'zh-CN' : 'en';
    if (!ok) return;
    preload();
    if (!needsCheck) return;
    // Cloudflare Turnstile, rendered on demand. It renews its own token before it expires.
    const s = document.createElement('script');
    s.src = 'https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit';
    s.async = true;
    s.onload = () => {
      const ts = (window as unknown as { turnstile: Turnstile }).turnstile;
      ts.render(widget!, {
        sitekey: TURNSTILE_SITE_KEY,
        language: lang === 'zh' ? 'zh-cn' : 'en',
        theme: 'dark',
        callback: (tok: string) => (token = tok),
        'expired-callback': () => (token = null),
        'error-callback': () => (token = null),
      });
    };
    document.head.append(s);
  });

  async function onStart() {
    if (!ready || starting) return;
    starting = true;
    try {
      await start(token);
    } finally {
      starting = false;
    }
  }
</script>

<main>
  <header>
    <img src={FISH} class="mark" alt="" draggable="false" />
    <h1>Navisual <span>{t('title')}</span></h1>
  </header>
  <p class="lead">{t('lead')}</p>

  {#if trial.phase === 'ended'}
    <section class="card">
      <h2>{t('endedTitle')}</h2>
      <p>{t('ended')}</p>
    </section>
  {/if}

  <p class="intro">{t('compareIntro')}</p>
  <table>
    <thead>
      <tr><th></th><th>{t('colTrial')}</th><th class="app">{t('colApp')}</th></tr>
    </thead>
    <tbody>
      <tr><th>{t('rowWhere')}</th><td>{t('rowWhereTrial')}</td><td>{t('rowWhereApp')}</td></tr>
      <tr><th>{t('rowFollow')}</th><td>{t('rowFollowTrial')}</td><td>{t('rowFollowApp')}</td></tr>
      <tr><th>{t('rowSees')}</th><td>{t('rowSeesTrial')}</td><td>{t('rowSeesApp')}</td></tr>
      <tr><th>{t('rowSteps')}</th><td>{t('rowStepsTrial', { n: TRIAL_STEPS })}</td><td>{t('rowStepsApp')}</td></tr>
    </tbody>
  </table>
  {#if isMac}<p class="muted">{t('macNote')}</p>{/if}

  {#if !ok}
    <p class="notice">{t('unsupported')}</p>
  {:else if trial.phase === 'start'}
    <section class="card">
      <p>{t('startHow')}</p>
      <p class="muted">{t('closeFirst')}</p>
      {#if needsCheck}<div class="check" bind:this={widget}></div>{/if}
      <button class="btn-primary cta" disabled={!ready || starting} onclick={onStart}>
        {ready ? t('start') : t('checking')}
      </button>
      {#if trial.notice}<p class="notice">{trial.notice}</p>{/if}
    </section>
  {:else if trial.phase === 'running'}
    <section class="card">
      <p>{t('running')}</p>
      {#if !trial.pipOpen}<button class="btn-primary" onclick={openWindow}>{t('reopen')}</button>{/if}
      {#if trial.notice && !trial.pipOpen}<p class="notice">{trial.notice}</p>{/if}
    </section>
  {/if}

  <!-- One orange action on the page: Start while there is one, the download once it has ended. -->
  <p class="download">
    <!-- A new tab while a trial runs: leaving this page would close the floating window with it. -->
    <a class={trial.phase === 'ended' ? 'btn-primary cta' : 'btn-ghost cta'} href={siteUrl('/')}
      target={trial.phase === 'running' ? '_blank' : undefined} rel="noopener"
      onclick={() => downloadClick(trial.phase === 'ended' ? 'ended' : 'start')}>{downloadLabel()}</a>
  </p>
  <p class="muted small">{t('privacy')} <a href={siteUrl('/privacy.html')}>{t('privacyLink')}</a></p>
</main>

<style>
  :global(body:not(.pip)) {
    font-size: 16px;
    line-height: 1.6;
  }
  :global(html:lang(zh-CN) body:not(.pip)) {
    line-height: 1.75;
  }
  main {
    max-width: 760px;
    margin: 0 auto;
    padding: 40px 20px 56px;
  }
  header {
    display: flex;
    align-items: center;
    gap: 12px;
  }
  .mark {
    width: 36px;
    height: 36px;
  }
  h1 {
    margin: 0;
    font-size: 28px;
    font-weight: 700;
    letter-spacing: -0.02em;
  }
  h1 span {
    font-weight: 500;
    color: var(--text-secondary);
  }
  h2 {
    margin: 0 0 4px;
    font-size: 18px;
  }
  .lead {
    font-size: 18px;
    color: var(--text-secondary);
    margin: 10px 0 24px;
  }
  .intro {
    margin: 0 0 6px;
    color: var(--text-secondary);
  }
  table {
    border-collapse: separate;
    border-spacing: 0;
    width: 100%;
    margin: 0 0 20px;
    font-size: 14.5px;
    background: var(--surface-1);
    border: 1px solid var(--border);
    border-radius: var(--r-md);
    overflow: hidden;
  }
  th,
  td {
    text-align: left;
    vertical-align: top;
    padding: 10px 12px;
    border-bottom: 1px solid var(--border);
  }
  tbody tr:last-child th,
  tbody tr:last-child td {
    border-bottom: none;
  }
  thead th {
    background: var(--surface-2);
    font-weight: 600;
  }
  thead th.app {
    color: var(--accent-400);
  }
  tbody th {
    white-space: nowrap;
    color: var(--text-secondary);
    font-weight: 600;
  }
  td {
    color: var(--text-primary);
  }
  .card {
    background: var(--surface-1);
    border: 1px solid var(--border);
    border-radius: var(--r-md);
    padding: 16px 18px;
    margin: 0 0 16px;
  }
  .card p {
    margin: 0 0 8px;
  }
  .check {
    margin: 10px 0;
  }
  /* The site's .cta: a large pill. */
  .cta {
    display: inline-block;
    font-size: 16px;
    padding: 12px 32px;
    border-radius: var(--r-pill);
    margin-top: 4px;
  }
  .download {
    margin: 8px 0 20px;
  }
  .notice {
    color: var(--warning);
  }
  .muted {
    color: var(--text-secondary);
  }
  .small {
    font-size: 13.5px;
  }
</style>
