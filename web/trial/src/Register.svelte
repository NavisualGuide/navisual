<script lang="ts">
  // The registration card (web-trial-plan.md 8.5): email, then the code from the email. Used on
  // the page and in the floating window; `compact` is the window's narrower look.
  // Its buttons are grey: the one orange action stays the download (App.svelte), which is where
  // registering leads.
  import { reg, sendCode, resendCode, confirmCode, otherEmail } from './signup.svelte';
  import { t, lang, siteUrl } from './i18n';
  import { PROMO } from './config';

  let { compact = false }: { compact?: boolean } = $props();
  const coins = PROMO.coins;
  const date = lang === 'zh' ? PROMO.ends.zh : PROMO.ends.en;
  const sp = lang === 'zh' ? '' : ' ';

  function onKey(e: KeyboardEvent, f: () => unknown) {
    if (e.key === 'Enter') {
      e.preventDefault();
      f();
    }
  }
</script>

<div class="reg" class:compact>
  {#if reg.step === 'done'}
    <p class="done">🎁 {t('regDone', { email: reg.email, coins })}</p>
  {:else if reg.step === 'taken'}
    <p class="done">{t('regTaken')}</p>
    <button class="link" onclick={otherEmail}>{t('regOther')}</button>
  {:else}
    <p class="title">🎁 {t('regTitle', { coins })}</p>
    {#if reg.step === 'email'}
      <p class="lead">{t('regLead', { date })}</p>
      <div class="row">
        <input type="email" autocomplete="email" placeholder={t('regEmail')} aria-label={t('regEmail')}
          bind:value={reg.email} onkeydown={(e) => onKey(e, sendCode)} disabled={reg.busy} />
        <button class="btn-ghost" disabled={reg.busy || !reg.email.trim()} onclick={sendCode}>{t('regSend')}</button>
      </div>
      <!-- One line, spaces from `sp`: Chinese puts none between the words and the links. -->
      <p class="fine">{t('regAgree')}{sp}<a href={siteUrl('/terms.html')} target="_blank" rel="noopener">{t('regTerms')}</a>{sp}{t('regAnd')}{sp}<a href={siteUrl('/privacy.html')} target="_blank" rel="noopener">{t('regPrivacy')}</a>{t('regEnd')}</p>
    {:else}
      <p class="lead">{t('regSent', { email: reg.email })}</p>
      <div class="row">
        <input inputmode="numeric" autocomplete="one-time-code" placeholder={t('regCode')} aria-label={t('regCode')}
          bind:value={reg.code} onkeydown={(e) => onKey(e, confirmCode)} disabled={reg.busy} />
        <button class="btn-ghost" disabled={reg.busy || !reg.code.trim()} onclick={confirmCode}>{t('regConfirm')}</button>
      </div>
      <p class="fine">{t('regHelp')}</p>
      <p class="links">
        <button class="link" disabled={reg.busy} onclick={resendCode}>{t('regResend')}</button>
        <button class="link" disabled={reg.busy} onclick={otherEmail}>{t('regOther')}</button>
      </p>
    {/if}
    {#if reg.notice}<p class="notice">{reg.notice}</p>{/if}
  {/if}
</div>

<style>
  .reg p {
    margin: 0 0 8px;
  }
  .title {
    font-weight: 600;
    color: var(--text-primary);
  }
  .lead,
  .fine {
    color: var(--text-secondary);
  }
  .fine {
    font-size: 0.85em;
  }
  .done {
    color: var(--text-primary);
  }
  .row {
    display: flex;
    gap: 8px;
    margin: 0 0 8px;
  }
  .compact .row {
    flex-direction: column;
  }
  input {
    flex: 1;
    min-width: 0;
    box-sizing: border-box;
    font-family: inherit;
    font-size: 14px;
    padding: 9px 12px;
    border-radius: var(--r-md);
    background: var(--surface-2);
    color: var(--text-primary);
    border: 1px solid var(--border-strong);
    outline: none;
  }
  input:focus {
    border-color: var(--accent-500);
    box-shadow: 0 0 0 3px var(--accent-soft);
  }
  .links {
    display: flex;
    gap: 14px;
    flex-wrap: wrap;
  }
  .link {
    background: none;
    border: none;
    padding: 0;
    color: var(--accent-400);
    text-decoration: underline;
    font-size: 0.9em;
  }
  .link:disabled {
    opacity: 0.5;
  }
  .notice {
    color: var(--warning);
  }
</style>
