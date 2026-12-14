<script lang="ts">
  // The floating window (Document Picture-in-Picture): the task, the step, the "look here"
  // picture, and the buttons. It lives in its own document, so focus, timers and events here
  // belong to that window.
  import { trial, go, next, wrong, reply, share, speakAgain, currentStep, frame } from './trial.svelte';
  import { drawZoom } from './screen';
  import { t, siteUrl } from './i18n';
  import { DWELL_MS, TRIAL_STEPS } from './config';

  let task = $state('');
  let answer = $state('');
  let zoom: HTMLCanvasElement | undefined = $state();
  let hasBox = $state(false);
  let dwelling = $state(false);
  let dwellTimer: ReturnType<typeof setTimeout> | null = null;

  const step = $derived(trial.steps[trial.idx]);
  const multi = $derived(trial.steps.length > 1);

  // Redraw the picture for every new step.
  $effect(() => {
    void trial.shown;
    const f = frame();
    const s = currentStep();
    hasBox = !!(zoom && f && s && drawZoom(zoom, f, s.target_bbox));
  });

  function startDwell() {
    if (trial.busy || !step) return;
    dwelling = true;
    dwellTimer = setTimeout(() => {
      stopDwell();
      next();
    }, DWELL_MS);
  }
  function stopDwell() {
    if (dwellTimer) clearTimeout(dwellTimer);
    dwellTimer = null;
    dwelling = false;
  }
</script>

<main>
  {#if trial.phase === 'ended'}
    <p class="step">{t('errExhausted', { n: TRIAL_STEPS })}</p>
    <p>{t('ended')}</p>
    <a class="primary big" href={siteUrl('/')} target="_blank" rel="noopener">{t('download')}</a>
  {:else}
    <div class="row">
      <textarea bind:value={task} placeholder={t('taskPlaceholder')} rows="2"
        onkeydown={(e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); go(task); } }}></textarea>
    </div>
    <div class="row between">
      <button class="primary" disabled={trial.busy || !task.trim()} onclick={() => go(task)}>{t('go')}</button>
      <span class="muted">{t('stepsLeft', { n: trial.remaining })}</span>
    </div>

    {#if !trial.sharing}
      <p class="notice">{trial.notice || t('shareFailed')}</p>
      <button class="primary" onclick={share}>{t('shareAgain')}</button>
    {:else}
      <p class="step" aria-live="polite">
        {#if trial.busy}{t('looking')}{:else if step}{step.instruction}{:else}{t('idle')}{/if}
      </p>
      {#if trial.notice}<p class="notice">{trial.notice}</p>{/if}

      <canvas bind:this={zoom} width="720" height="400" class:hidden={!step || !hasBox || trial.busy}></canvas>
      {#if step && !trial.busy}
        {#if hasBox}
          <p class="muted small">{t('estimate')}</p>
        {:else if step.target_text}
          <p class="muted small">{t('noBox')}</p>
        {/if}
        {#if multi}<p class="muted small">{t('stepOf', { i: trial.idx + 1, n: trial.steps.length })}</p>{/if}
      {/if}

      {#if trial.needsInput && step && !trial.busy}
        <div class="row">
          <input bind:value={answer} placeholder={t('answerPlaceholder')}
            onkeydown={(e) => { if (e.key === 'Enter') { reply(answer); answer = ''; } }} />
          <button onclick={() => { reply(answer); answer = ''; }} disabled={!answer.trim()}>{t('answer')}</button>
        </div>
      {/if}

      <div class="row">
        <button class="next" class:dwell={dwelling} disabled={trial.busy || !step}
          onclick={() => { stopDwell(); next(); }} onpointerenter={startDwell} onpointerleave={stopDwell}>{t('next')}</button>
        <button disabled={trial.busy || !step} onclick={wrong}>{t('wrong')}</button>
        <button disabled={!step} onclick={speakAgain} title={t('speak')} aria-label={t('speak')}>🔊</button>
      </div>
      <p class="muted small">{t('dwellHint')}</p>
    {/if}
    <p class="small"><a href={siteUrl('/')} target="_blank" rel="noopener">{t('download')}</a></p>
  {/if}
</main>

<style>
  /* The window's own body (trial.svelte.ts sets the class), not the page's. */
  :global(body.pip) {
    margin: 0;
    background: #15171c;
    color: #eef0f3;
    font: 15px/1.45 system-ui, 'Segoe UI', 'Microsoft YaHei', sans-serif;
  }
  main {
    padding: 12px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .row {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  .between {
    justify-content: space-between;
  }
  textarea,
  input {
    flex: 1;
    font: inherit;
    color: inherit;
    background: #20232a;
    border: 1px solid #3a3f4a;
    border-radius: 6px;
    padding: 6px 8px;
    resize: vertical;
  }
  button,
  .big {
    font: inherit;
    color: inherit;
    background: #2a2e37;
    border: 1px solid #444a56;
    border-radius: 6px;
    padding: 6px 12px;
    cursor: pointer;
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .primary {
    background: #2563eb;
    border-color: #2563eb;
    color: #fff;
  }
  .big {
    display: inline-block;
    text-align: center;
    text-decoration: none;
    padding: 10px 14px;
  }
  .step {
    font-size: 16px;
    margin: 4px 0;
  }
  .notice {
    color: #ffcf70;
    margin: 0;
  }
  .muted {
    color: #9aa3b2;
  }
  .small {
    font-size: 13px;
    margin: 0;
  }
  a {
    color: #8ab4ff;
  }
  canvas {
    width: 100%;
    height: auto;
    border-radius: 6px;
    background: #000;
  }
  canvas.hidden {
    display: none;
  }
  /* Dwell to continue: a bar fills along the bottom of Next while the mouse rests on it. */
  .next {
    position: relative;
    overflow: hidden;
  }
  .next::after {
    content: '';
    position: absolute;
    left: 0;
    bottom: 0;
    height: 4px;
    width: 0;
    background: #ffb020;
  }
  .next.dwell::after {
    width: 100%;
    transition: width 1s linear;
  }
</style>
