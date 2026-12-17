<script lang="ts">
  // The floating window (Document Picture-in-Picture): the task, the step, the "look here"
  // picture, and the buttons. It lives in its own document, so focus, timers and events here
  // belong to that window. Laid out like the app's panel (src/App.svelte): titlebar with the
  // goldfish, the task box over the orange button, the step in a card, the action row.
  import { trial, submit, newTask, next, wrong, share, shareWholeScreen, stopSharing, speakAgain, currentStep, frame, shotUrl } from './trial.svelte';
  import { downloadClick } from './relay';
  import Register from './Register.svelte';
  import { offerLive, reg } from './signup.svelte';
  import { PROMO } from './config';
  import { drawZoom } from './screen';
  import { t, siteUrl, downloadLabel } from './i18n';
  import { FISH } from './fish';
  import { DWELL_MS, TRIAL_STEPS } from './config';

  /** The step's text to paste was copied (the button says so until the next step). */
  let copied = $state(false);
  let zoom: HTMLCanvasElement | undefined = $state();
  let hasBox = $state(false);
  let dwelling = $state(false);
  /** Showing the whole picture the AI got, in place of the zoom. */
  let whole = $state(false);
  // The registration offer while steps go on (web-trial-plan.md 8.5): one line, opened only by
  // the user, so the steps keep the window. The page may be minimized, so it is offered here too.
  let regOpen = $state(false);
  let dwellTimer: ReturnType<typeof setTimeout> | null = null;

  const step = $derived(trial.steps[trial.idx]);
  const multi = $derived(trial.steps.length > 1);

  // Redraw the picture for every new step.
  $effect(() => {
    void trial.shown;
    whole = false;
    copied = false;
    const f = frame();
    const s = currentStep();
    hasBox = !!(zoom && f && s && drawZoom(zoom, f, s.target_bbox));
  });

  // A dwell starts only when the user moves the mouse onto Next: never because the pointer was
  // already resting there when a step came in, nor because the layout moved Next under a still
  // pointer (founder, 2026-12-15). `armed` drops with every new step and comes back once the
  // mouse moves somewhere else in this window, or comes into it from outside.
  let nextBtn: HTMLButtonElement | undefined = $state();
  let armed = false;

  $effect(() => {
    void trial.shown;
    void trial.idx;
    void trial.busy;
    stopDwell();
    armed = false;
  });

  $effect(() => {
    const btn = nextBtn;
    const doc = btn?.ownerDocument;
    if (!btn || !doc) return;
    const onMove = (e: PointerEvent) => {
      // A pointer event the browser makes up after a layout change has no movement.
      if (!e.movementX && !e.movementY) return;
      if (!btn.contains(e.target as Node)) armed = true;
      else if (armed && !dwelling) startDwell();
    };
    const onOver = (e: PointerEvent) => {
      if (e.relatedTarget === null) armed = true;
    };
    doc.addEventListener('pointermove', onMove);
    doc.addEventListener('pointerover', onOver);
    return () => {
      doc.removeEventListener('pointermove', onMove);
      doc.removeEventListener('pointerover', onOver);
    };
  });

  /** Copy the step's `clipboard` text, which the app puts on the clipboard itself. A page may
   * write the clipboard only on a click, and only from the window clicked: this one. */
  async function copyClip(text: string, el: HTMLElement) {
    try {
      await el.ownerDocument.defaultView!.navigator.clipboard.writeText(text);
      copied = true;
    } catch {
      // Refused: select the text, so Ctrl+C copies it.
      const sel = el.ownerDocument.getSelection();
      const code = el.parentElement?.querySelector('code');
      if (sel && code) sel.selectAllChildren(code);
    }
  }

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

<div class="shell">
  <header class="titlebar">
    <img src={FISH} class="mark" alt="Navisual" draggable="false" />
    <span class="title" aria-hidden="true">Navisual</span>
    {#if trial.phase !== 'ended'}
      <span class="left">{t('stepsLeft', { n: trial.remaining })}</span>
    {/if}
  </header>

  <main>
    {#if trial.phase === 'ended'}
      <section class="card">
        <p class="text">{t('errExhausted', { n: TRIAL_STEPS })}</p>
        <p class="note">{t('ended')}</p>
      </section>
      {#if offerLive()}<section class="card"><Register compact /></section>{/if}
      <a class="btn-primary full big" href={siteUrl('/')} target="_blank" rel="noopener" onclick={() => downloadClick('ended')}>{downloadLabel()}</a>
    {:else}
      <section class="task">
        <textarea bind:value={trial.draft} rows="2"
          placeholder={!trial.task ? t('taskPlaceholder') : trial.needsInput ? t('answerPlaceholder') : t('followUpPlaceholder')}
          onkeydown={(e) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); submit(trial.draft); } }}></textarea>
        <div class="send-row">
          <button class="btn-primary grow" disabled={trial.busy || !trial.draft.trim()} onclick={() => submit(trial.draft)}>
            {!trial.task ? t('go') : trial.needsInput ? t('sendAnswer') : t('followUp')}
          </button>
          {#if trial.task}
            <button class="new-task" disabled={trial.busy} onclick={newTask}>{t('newTask')}</button>
          {/if}
        </div>
      </section>

      {#if !trial.sharing}
        <section class="card">
          <p class="warn">{trial.notice || t('shareFailed')}</p>
        </section>
        <button class="btn-primary full" onclick={share}>{t('shareAgain')}</button>
        <!-- Sharing stopped: often the end of a task, a moment to register (8.5). -->
        {#if trial.shown > 0 && offerLive()}<section class="card"><Register compact /></section>{/if}
      {:else}
        <section class="card" aria-live="polite">
          {#if trial.busy}
            <p class="text thinking">{t('thinking')}</p>
          {:else if step}
            {#if multi}<span class="counter">{t('stepOf', { i: trial.idx + 1, n: trial.steps.length })}</span>{/if}
            <p class="text">{step.instruction}</p>
            {#if step.clipboard?.trim()}
              <div class="paste">
                <span class="paste-label">{t('pasteLabel')}</span>
                <code>{step.clipboard}</code>
                <button class="copy" onclick={(e) => copyClip(step.clipboard ?? '', e.currentTarget)}>{copied ? t('copied') : t('copy')}</button>
              </div>
            {/if}
          {:else}
            <p class="idle">{t('idle')}</p>
          {/if}
          {#if trial.notice}<p class="warn">{trial.notice}</p>{/if}
          {#if trial.surface !== 'monitor' && !trial.busy}
            <p class="warn">{t('notWholeScreen')}</p>
            <button class="link" onclick={shareWholeScreen}>{t('shareWhole')}</button>
          {/if}

          <canvas bind:this={zoom} width="720" height="400" class:hidden={!step || !hasBox || trial.busy || whole}></canvas>
          {#if whole && !trial.busy && shotUrl()}
            <button class="shot" onclick={() => (whole = false)} title={t('hideShot')}>
              <img src={shotUrl()} alt={t('seeShot')} />
            </button>
            <p class="note">{t('shotNote')}</p>
          {:else if step && !trial.busy}
            {#if hasBox}
              <p class="note">{t('estimate')}</p>
            {:else if step.target_text}
              <p class="note">{t('noBox')}</p>
            {/if}
          {/if}
          {#if !trial.busy && shotUrl() && (step || trial.notice)}
            <button class="link" onclick={() => (whole = !whole)}>{whole ? t('hideShot') : t('seeShot')}</button>
          {/if}

          {#if step && !trial.busy}
            <div class="wrong-row">
              <button class="wrong" onclick={wrong}>{t('wrong')}</button>
            </div>
          {/if}
        </section>

        <div class="actions">
          <button class="action next" class:dwell={dwelling} disabled={trial.busy || !step} bind:this={nextBtn}
            onclick={() => { stopDwell(); next(); }} onpointerleave={stopDwell}>{t('next')}</button>
          <button class="action icon" disabled={!step} onclick={speakAgain} title={t('speak')} aria-label={t('speak')}>🔊</button>
        </div>
        <p class="hint">{t('dwellHint')}</p>
      {/if}
      {#if trial.sharing && trial.shown > 0 && offerLive() && (reg.step !== 'done' || regOpen)}
        {#if regOpen}
          <section class="card"><Register compact /></section>
          <button class="link" onclick={() => (regOpen = false)}>{t('regHide')}</button>
        {:else}
          <button class="link" onclick={() => (regOpen = true)}>🎁 {t('regTitle', { coins: PROMO.coins })}</button>
        {/if}
      {/if}
      <p class="foot">
        <a href={siteUrl('/')} target="_blank" rel="noopener" onclick={() => downloadClick('window')}>{downloadLabel()}</a>
        {#if trial.sharing}<button class="link stop" onclick={stopSharing}>{t('stopSharing')}</button>{/if}
      </p>
    {/if}
  </main>
</div>

<style>
  /* The window's own body (trial.svelte.ts sets the class): the panel's surface. */
  :global(body.pip) {
    background: var(--surface-1);
    font-size: 13px;
  }
  .shell {
    display: flex;
    flex-direction: column;
    min-height: 100vh;
  }
  .titlebar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 12px 14px 8px;
    user-select: none;
  }
  .mark {
    width: 18px;
    height: 18px;
    border-radius: 5px;
  }
  .title {
    font-size: 14px;
    font-weight: 600;
    letter-spacing: -0.01em;
  }
  .left {
    margin-left: auto;
    font-size: 11px;
    font-weight: 500;
    color: var(--accent-400);
    background: var(--accent-soft);
    border-radius: var(--r-pill);
    padding: 3px 10px;
  }
  main {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 4px 12px 12px;
  }
  .task {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  textarea {
    width: 100%;
    box-sizing: border-box;
    font-family: inherit;
    font-size: 13.5px;
    line-height: 1.5;
    padding: 10px 12px;
    border-radius: var(--r-md);
    background: var(--surface-2);
    color: var(--text-primary);
    border: 1px solid transparent;
    outline: none;
    resize: none;
    transition:
      border-color 120ms ease-out,
      box-shadow 120ms ease-out;
  }
  textarea:focus {
    border-color: var(--accent-500);
    box-shadow: 0 0 0 3px var(--accent-soft);
  }
  .full {
    width: 100%;
  }
  .big {
    display: block;
    box-sizing: border-box;
    text-align: center;
    padding: 10px 14px;
    border-radius: var(--r-pill);
  }
  /* The app's step card (.latest-box). */
  .card {
    background: var(--surface-2);
    border-radius: var(--r-md);
    padding: 12px 14px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .counter {
    font-size: 11px;
    font-weight: 500;
    color: var(--text-tertiary);
  }
  .text {
    font-size: 15px;
    font-weight: 500;
    line-height: 1.45;
    letter-spacing: -0.005em;
    margin: 0;
  }
  .thinking {
    color: var(--text-secondary);
  }
  .idle {
    margin: 0;
    color: var(--text-secondary);
    font-size: 13px;
  }
  .warn {
    margin: 0;
    color: var(--warning);
    font-size: 12.5px;
  }
  .note {
    margin: 0;
    font-size: 11.5px;
    color: var(--text-tertiary);
  }
  canvas {
    width: 100%;
    height: auto;
    border-radius: var(--r-sm);
    background: var(--surface-0);
  }
  canvas.hidden {
    display: none;
  }
  .send-row {
    display: flex;
    gap: 6px;
  }
  .grow {
    flex: 1;
  }
  /* ＋ New task: quiet, like ✗ Wrong, so the orange button stays the one to press. */
  .new-task,
  .copy {
    background: transparent;
    color: var(--text-secondary);
    border: 1px solid var(--border-strong);
    font-size: 12px;
    padding: 5px 12px;
    white-space: nowrap;
  }
  .new-task:hover:not(:disabled),
  .copy:hover {
    color: var(--text-primary);
    border-color: var(--accent-500);
  }
  /* The text the step says to paste, which the app would have put on the clipboard. */
  .paste {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    font-size: 12.5px;
  }
  .paste-label {
    color: var(--text-secondary);
  }
  .paste code {
    flex: 1 1 160px;
    min-width: 0;
    overflow-wrap: anywhere;
    user-select: all;
    background: var(--surface-0);
    border-radius: var(--r-sm);
    padding: 4px 8px;
    font-family: ui-monospace, Consolas, monospace;
  }
  .wrong-row {
    margin-top: 4px;
  }
  /* The app's ✗ Wrong: a quiet outlined pill that warms to red on hover. */
  .wrong {
    background: transparent;
    color: var(--text-secondary);
    border: 1px solid var(--border-strong);
    font-size: 12px;
    padding: 5px 12px;
  }
  .wrong:hover {
    background: rgba(239, 68, 68, 0.12);
    color: var(--danger);
    border-color: rgba(239, 68, 68, 0.35);
  }
  /* The app's action row: pills, Next in the soft orange. */
  .actions {
    display: flex;
    gap: 6px;
  }
  .action {
    flex: 1;
    padding: 9px 6px;
    font-size: 12.5px;
    font-weight: 600;
    background: var(--surface-3);
    color: var(--text-secondary);
  }
  .action:disabled {
    opacity: 0.35;
    cursor: not-allowed;
  }
  .action.icon {
    flex: 0 0 38px;
    padding: 9px 0;
  }
  .action.icon:hover:not(:disabled) {
    background: var(--surface-4);
    color: var(--text-primary);
  }
  .next {
    background: var(--accent-soft);
    color: var(--accent-400);
    position: relative;
    overflow: hidden;
    isolation: isolate;
  }
  .next:not(:disabled):hover {
    background: var(--accent-soft-strong);
  }
  /* Dwell to continue: the pill fills with orange from the left while the mouse rests on it. */
  .next::before {
    content: '';
    position: absolute;
    inset: 0 100% 0 0;
    z-index: -1;
    background: var(--accent-soft-strong);
  }
  .next.dwell::before {
    right: 0;
    transition: right 1s linear;
  }
  .hint {
    margin: 0;
    font-size: 11px;
    color: var(--text-tertiary);
    line-height: 1.45;
  }
  .foot {
    margin: 4px 0 0;
    font-size: 12px;
    display: flex;
    align-items: center;
    gap: 12px;
  }
  /* Text buttons: the base pill style off. */
  .link {
    background: none;
    border: none;
    padding: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--accent-400);
    cursor: pointer;
    align-self: flex-start;
  }
  .link:hover {
    text-decoration: underline;
  }
  .stop {
    margin-left: auto;
    color: var(--text-secondary);
  }
  /* The whole picture: click it to go back to the zoom. */
  .shot {
    padding: 0;
    border: none;
    background: none;
    border-radius: var(--r-sm);
    cursor: zoom-out;
  }
  .shot img {
    display: block;
    width: 100%;
    height: auto;
    border-radius: var(--r-sm);
  }
</style>
