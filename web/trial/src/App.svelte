<script lang="ts">
  // The page at navisualguide.com/try: what the trial is and is not (web-trial-plan.md 3.1),
  // Start, and the download. The steps themselves happen in the floating window (Pip.svelte).
  import { onMount } from 'svelte';
  import { trial, start, openWindow, supported, preload } from './trial.svelte';
  import { t, lang, siteUrl } from './i18n';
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
  <h1>Navisual <span>{t('title')}</span></h1>
  <p class="lead">{t('lead')}</p>

  {#if trial.phase === 'ended'}
    <h2>{t('endedTitle')}</h2>
    <p>{t('ended')}</p>
  {/if}

  <p>{t('compareIntro')}</p>
  <table>
    <thead>
      <tr><th></th><th>{t('colTrial')}</th><th>{t('colApp')}</th></tr>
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
    <p>{t('startHow')}</p>
    <p class="muted">{t('closeFirst')}</p>
    {#if needsCheck}<div class="check" bind:this={widget}></div>{/if}
    <button class="primary big" disabled={!ready || starting} onclick={onStart}>
      {ready ? t('start') : t('checking')}
    </button>
    {#if trial.notice}<p class="notice">{trial.notice}</p>{/if}
  {:else if trial.phase === 'running'}
    <p>{t('running')}</p>
    {#if !trial.pipOpen}<button class="primary" onclick={openWindow}>{t('reopen')}</button>{/if}
    {#if trial.notice && !trial.pipOpen}<p class="notice">{trial.notice}</p>{/if}
  {/if}

  <p><a class="primary big" href={siteUrl('/')}>{t('download')}</a></p>
  <p class="muted small">{t('privacy')} <a href={siteUrl('/privacy.html')}>{t('privacyLink')}</a></p>
</main>

<style>
  :global(body) {
    margin: 0;
    background: #fafafa;
    color: #1d2330;
    font: 16px/1.55 system-ui, 'Segoe UI', 'Microsoft YaHei', sans-serif;
  }
  :global(body.pip) {
    background: #15171c;
  }
  main {
    max-width: 760px;
    margin: 0 auto;
    padding: 32px 20px 48px;
  }
  h1 {
    margin: 0 0 4px;
    font-size: 28px;
  }
  h1 span {
    font-weight: 400;
    color: #5b6475;
  }
  .lead {
    font-size: 18px;
    margin-top: 0;
  }
  table {
    border-collapse: collapse;
    width: 100%;
    margin: 8px 0 16px;
    font-size: 15px;
  }
  th,
  td {
    text-align: left;
    vertical-align: top;
    padding: 8px 10px;
    border-bottom: 1px solid #e3e6ec;
  }
  thead th {
    background: #f0f2f6;
  }
  tbody th {
    white-space: nowrap;
    color: #5b6475;
    font-weight: 600;
  }
  button {
    font: inherit;
    border-radius: 8px;
    border: 1px solid #c9ced8;
    background: #fff;
    padding: 8px 14px;
    cursor: pointer;
  }
  button:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .primary {
    background: #2563eb;
    border-color: #2563eb;
    color: #fff;
  }
  .big {
    display: inline-block;
    padding: 12px 22px;
    font-size: 17px;
    text-decoration: none;
    border-radius: 8px;
  }
  a {
    color: #2563eb;
  }
  a.primary {
    color: #fff;
  }
  .check {
    margin: 8px 0;
  }
  .notice {
    color: #a35b00;
  }
  .muted {
    color: #5b6475;
  }
  .small {
    font-size: 14px;
  }
</style>
