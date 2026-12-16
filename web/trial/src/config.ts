// The web trial's fixed values. Nothing here is a secret.

export const SUPABASE_URL = 'https://gwekzberpfuxsoddwwqj.supabase.co';
// Supabase's publishable key: public by design, the same one the app ships (ai/config.rs).
export const PUBLISHABLE_KEY = 'sb_publishable_JdJ3ukbsp7aw5w5jPXNEyQ_45lW9VHK';
// What the relay knows the page by (relay webtrial.ts isWebTrial). Bump the number when the
// page changes what it sends.
export const APP_VERSION = 'web-trial/1';
// Cloudflare Turnstile's site key, public by design: the "Navisual web trial" widget, made by the
// founder 2026-12-14 for navisualguide.com. VITE_TURNSTILE_SITE_KEY overrides it at build time
// (an empty value shows no check, which only a relay with WEB_TRIAL=noverify serves; Cloudflare's
// test key 1x00000000000000000000AA always passes).
export const TURNSTILE_SITE_KEY: string = import.meta.env.VITE_TURNSTILE_SITE_KEY ?? '0x4AAAAAAGunsgsC2PK6qE_-';

// The app's capture cap and JPEG quality (capture/mod.rs: MAX_CAP_W/H, AI_JPEG_QUALITY).
export const MAX_W = 1536;
export const MAX_H = 768;
export const JPEG_Q = 0.75;

// Shown before the relay answers; the relay's count (WEB_TRIAL_STEPS) is the one that holds.
export const TRIAL_STEPS = 10;

// The home page, not the installer: it carries the SmartScreen note and the rest.
export const SITE = 'https://navisualguide.com';

// Resting the mouse on Next continues: a hover does not make the small window the active one,
// so a menu open in the guided app stays open (web-trial-plan.md 7.1).
export const DWELL_MS = 1000;

// The registration offer (web-trial-plan.md 8.5): the NEWYEAR2027 campaign, written down here as
// the home page's strip writes it. The page cannot ask the relay (its offer needs a device hash),
// so retuning or closing the campaign means changing this too (run-promotion skill, section 6).
// Past ENDS_AT the card is not shown. ENDS_AT is Beijing 23:59:59 on 31 March, as the campaign row.
export const PROMO = {
  coins: 500,
  endsAt: Date.parse('2027-03-31T15:59:59Z'),
  ends: { en: '31 March 2027', zh: '2027 年 3 月 31 日' },
};
