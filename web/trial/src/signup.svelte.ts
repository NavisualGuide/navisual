// Registering on the web (web-trial-plan.md 8.5): one state for the page and the floating window,
// so an email registered in one shows as registered in the other.

import { PROMO } from './config';
import { t } from './i18n';
import { RegisterError, registeredEmail, resendRegisterCode, sendRegisterCode, verifyRegisterCode } from './relay';

type Step = 'email' | 'code' | 'done' | 'taken';

const already = registeredEmail();

export const reg = $state({
  step: (already ? 'done' : 'email') as Step,
  email: already,
  code: '',
  busy: false,
  /** An error or a note under the form, already in the page's language. */
  notice: '',
});

/** The offer is shown until the campaign's end (config.ts PROMO). */
export const offerLive = (): boolean => Date.now() < PROMO.endsAt;

function words(e: unknown): string {
  if (e instanceof RegisterError) {
    if (e.code === 'tooSoon') return t('regTooSoon');
    if (e.code === 'wrong') return t('regWrong');
    if (e.code === 'badEmail') return t('regBadEmail');
    return t('regFailed', { msg: e.message });
  }
  return t('regFailed', { msg: e instanceof Error ? e.message : String(e) });
}

async function run(f: () => Promise<void>) {
  if (reg.busy) return;
  reg.busy = true;
  reg.notice = '';
  try {
    await f();
  } catch (e) {
    if (e instanceof RegisterError && e.code === 'taken') {
      reg.step = 'taken';
    } else {
      reg.notice = words(e);
    }
  } finally {
    reg.busy = false;
  }
}

export function sendCode() {
  const email = reg.email.trim();
  if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
    reg.notice = t('regBadEmail');
    return;
  }
  return run(async () => {
    await sendRegisterCode(email);
    reg.email = email;
    reg.code = '';
    reg.step = 'code';
  });
}

export function resendCode() {
  return run(async () => {
    await resendRegisterCode(reg.email);
    reg.notice = t('regResent');
  });
}

export function confirmCode() {
  const code = reg.code.replace(/\s/g, '');
  if (!code) return;
  return run(async () => {
    await verifyRegisterCode(reg.email, code);
    reg.step = 'done';
  });
}

export function otherEmail() {
  reg.step = 'email';
  reg.code = '';
  reg.notice = '';
}
