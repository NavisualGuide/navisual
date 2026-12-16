<script lang="ts">
  // The page at navisualguide.com/try: what the trial is and is not (web-trial-plan.md 3.1),
  // Start, and the download. The steps themselves happen in the floating window (Pip.svelte).
  import { onMount } from 'svelte';
  import { trial, start, openWindow, supported, preload } from './trial.svelte';
  import { t, lang, siteUrl, downloadLabel } from './i18n';
  import { osName } from './os';
  import { FISH } from './fish';
  import { downloadClick } from './relay';
  import { TRIAL_STEPS, TURNSTILE_SITE_KEY } from './config';
  import Register from './Register.svelte';
  import { offerLive } from './signup.svelte';

  const ok = supported();
  const isMac = osName() === 'macOS';
  // A phone or tablet cannot share its screen with a page at all; it gets the demo and the link.
  const onPhone =
    (navigator as Navigator & { userAgentData?: { mobile?: boolean } }).userAgentData?.mobile === true ||
    /Android|iPhone|iPad|Mobi/i.test(navigator.userAgent);
  // The home page's demo: YouTube for English, the Chinese cut on Bilibili (YouTube is not reached
  // from the mainland). Same videos as index.html and zh/index.html.
  const demoSrc =
    lang === 'zh'
      ? 'https://player.bilibili.com/player.html?isOutside=true&bvid=BV11VkkzQEaZ&p=1&autoplay=0&danmaku=0&high_quality=1'
      : 'https://www.youtube-nocookie.com/embed/_C-3g769eig?rel=0';
  let copied = $state(false);
  async function copyLink() {
    try {
      await navigator.clipboard.writeText(location.href.split('#')[0]);
      copied = true;
    } catch {
      /* no clipboard: the address bar still has it */
    }
  }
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

  {#if !ok || trial.unsupported}
    <!-- Turned away at once, or found out at Start (trial.unsupported): the browsers that can. -->
    <section class="card">
      <p class="notice">{onPhone ? t('onPhone') : `${trial.unsupported && trial.notice ? trial.notice : t('unsupported')} ${t('watchDemo')}`}</p>
      <div class="demo">
        <iframe src={demoSrc} title="Navisual" loading="lazy" allowfullscreen
          allow="accelerometer; encrypted-media; gyroscope; picture-in-picture"></iframe>
      </div>
      <button class="btn-ghost" onclick={copyLink}>{copied ? t('copied') : t('copyLink')}</button>
    </section>
  {:else if trial.phase === 'start'}
    <section class="card">
      {#if trial.pending}<p class="handed">{t('handedTask', { task: trial.pending })}</p>{/if}
      <p>{t('startHow')}</p>
      <!-- Where "Entire screen" sits in the browser's own share box (drawn, not a screenshot:
           Chrome and Edge word their tabs a little differently). -->
      <div class="picker" aria-hidden="true">
        <span class="picker-title">{t('pickerTitle')}</span>
        <span class="tabs">
          <span class="tab">{t('pickerTab')}</span>
          <span class="tab">{t('pickerWindow')}</span>
          <span class="tab on">{t('pickerScreen')} <em>{t('pickerBest')}</em></span>
        </span>
      </div>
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

  <!-- Registering (web-trial-plan.md 8.5): once a step has been shown, or the steps are used up.
       Here as well as in the window, since closing the window brings the user back to this page. -->
  {#if ok && !trial.unsupported && (trial.shown > 0 || trial.phase === 'ended') && offerLive()}
    <section class="card"><Register /></section>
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
  .handed {
    font-weight: 600;
    color: var(--text-primary);
  }
  .picker {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 12px;
    margin: 4px 0 12px;
    font-size: 13.5px;
  }
  .picker-title {
    color: var(--text-secondary);
  }
  .tabs {
    display: inline-flex;
    gap: 2px;
    padding: 3px;
    background: var(--surface-2);
    border-radius: var(--r-sm);
  }
  .tab {
    padding: 4px 12px;
    border-radius: 6px;
    color: var(--text-tertiary);
  }
  .tab.on {
    color: var(--text-primary);
    background: var(--surface-4);
    box-shadow: 0 0 0 2px var(--accent-500);
  }
  .tab em {
    font-style: normal;
    font-size: 11.5px;
    color: var(--accent-400);
    margin-left: 4px;
  }
  .demo {
    position: relative;
    aspect-ratio: 16 / 9;
    margin: 10px 0 12px;
    border-radius: var(--r-sm);
    overflow: hidden;
    background: var(--surface-0);
  }
  .demo iframe {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    border: 0;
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
