// Single owner of managed-billing state (design "worth doing soon" #2, 2026-07-13).
//
// freeRemaining / coinBalanceMicro / tier used to be three App.svelte $states
// written from 6+ places (get_balance parsing in onMount, refreshBalance and the
// oauth_complete listener, plus the balance_update / coin_balance_update /
// trial_exhausted listeners and sign-out) — which is exactly why the F1/F6 class
// of bugs kept appearing: one pathway forgot one field, or two pathways disagreed
// on how tier derives. Every mutation now goes through the methods below; the
// get_balance response is parsed in ONE place; nothing outside this module
// assigns these fields.
//
// UI policy (when to open the exhausted modal, which copy to show) deliberately
// stays with the UI — this store owns the FACTS (what the relay said), and
// exposes them read-only in spirit: treat the fields as read-only outside.

import { invoke } from "@tauri-apps/api/core";

/** Shape of the backend `get_balance` command's response. */
export interface BalanceInfo {
  tier: string;
  free_remaining: number;
  coin_balance_microdollars: number;
  /** Coins the signup promo just granted; non-zero on the one response that granted. */
  promo_coins_granted?: number;
  /** The live signup offer, or null when no campaign is running. */
  promo_offer?: { coins: number; ends_at: string | null } | null;
  /** Ever bought coins; null/absent when the relay did not say. */
  purchased?: boolean | null;
}

/** 1 coin = $0.005 = 5,000 µ$ — fixed forever (S.2 coin model). */
export const MICRO_PER_COIN = 5_000;

/** Coins per request on each managed tier. The relay's prices are the real ones; these
 *  drive the picker's hints and the per-tier counts below. */
export const TIER_COINS: Record<string, number> = { free: 0, speed: 6, regular: 12, smart: 18 };

/** Coins one part of a tutorial costs to read on a paid managed tier: the relay bills a digest
 *  one part's price on any tier (relay `digest.ts`, 2026-12-10; 24 coins provisional). The
 *  relay's `X-Digest-Part-Price` overrides this once a paid response has carried it
 *  (`billing.digestPartCoins`), so a retune needs no release. */
export const DIGEST_PART_COINS = 24;

/** Coins a tutorial digest costs by its size, small, medium and large (relay `digest.ts`,
 *  founder 2026-12-12): what the request sends, estimated before it goes. The relay's
 *  `X-Digest-Prices` overrides them (`billing.digestSizeCoins`). */
export const DIGEST_SIZE_COINS: [number, number, number] = [12, 18, 24];

/** Coins a minute of tutorial video costs on managed, any tier, a started minute counted whole
 *  (relay `video.ts`, the founder's 6 of 2026-12-08, kept 2026-12-11). The relay's
 *  `X-Video-Minute-Price` overrides it (`billing.videoMinuteCoins`). */
export const VIDEO_MINUTE_COINS = 6;

/** How many requests `coins` buys on each paid tier, formatted with `fmt`. "The faster
 *  models" read as Speed while the figure beside it was Regular's (2026-11-22), so every
 *  sentence that counts requests names all three. */
export function requestsPerTier(coins: number, fmt: (n: number) => string) {
  return {
    speed: fmt(Math.floor(coins / TIER_COINS.speed)),
    regular: fmt(Math.floor(coins / TIER_COINS.regular)),
    smart: fmt(Math.floor(coins / TIER_COINS.smart)),
  };
}

class Billing {
  /** Free requests remaining on this device; null = not yet known. */
  freeRemaining = $state<number | null>(null);
  /** Coin balance in µ$ (divide by MICRO_PER_COIN for coins); null = unknown. */
  coinBalanceMicro = $state<number | null>(null);
  /** Coins a tutorial part costs, as the relay last said; null until it has. */
  digestPartCoins = $state<number | null>(null);
  /** Coins a digest costs by size (small, medium, large), as the relay last said; null until it has. */
  digestSizeCoins = $state<[number, number, number] | null>(null);
  /** Coins a minute of tutorial video costs, as the relay last said; null until it has. */
  videoMinuteCoins = $state<number | null>(null);
  /**
   * Whether this is a paying customer. Derived ONLY from the relay-reported
   * account tier — never from free_remaining (a paid account with unused free
   * requests is still "paid"; forcing such users into the free-tier UI was a
   * live-reported bug). Free-remaining is displayed separately regardless.
   */
  tier = $state<"free" | "paid">("free");
  /**
   * The live signup offer, as the relay reports it; null when none is running.
   *
   * Never hardcoded here. `grant_coins` is tunable with an UPDATE so the promotion can
   * be retuned or closed without a release, and a number baked into the UI would start
   * lying the moment it was -- in front of exactly the people being asked to sign up.
   */
  promoOffer = $state<{ coins: number; ends_at: string | null } | null>(null);
  /** Ever bought coins, as the relay last said; null = unknown (no Contact us on the low-coins banner). */
  purchased = $state<boolean | null>(null);
  /**
   * Coins a promo grant just added, for a one-time confirmation. The relay reports this
   * on the single response that granted, so it is latched here rather than mirrored:
   * the next balance refresh reports 0 and must not erase a message the user has not
   * read. Cleared by `clearPromoGranted()` once shown.
   */
  promoJustGranted = $state(0);

  /** Whole coins for display; null while the balance is unknown. */
  readonly coins = $derived(
    this.coinBalanceMicro == null ? null : Math.floor(this.coinBalanceMicro / MICRO_PER_COIN),
  );

  // Checkout-journey flow flags — shared by the Billing tab, the exhausted
  // modal, and the Account panel's Google button, which is why they live here
  // and not in any one component. True while the respective browser round-trip
  // is in flight; refreshBalance() (App) clears both when the user returns.
  /** Google OAuth round-trip (AccountPanel's "Continue with Google"). */
  oauthPending = $state(false);
  /**
   * A purchase is in flight: create_checkout has been called and we do not yet
   * know whether it yields a URL or an oauth_required bounce.
   *
   * Separate from `oauthPending` on purpose. buyCoins briefly borrowed that flag
   * (it needed a double-submit guard once Settings stopped closing up front), which
   * made one flag mean two things — the exhausted modal then announced "Signing in
   * with Google in your browser…" for a signed-in user's plain top-up.
   */
  buyPending = $state(false);
  checkoutPending = $state(false);

  /** THE one place a get_balance response becomes state. */
  applyBalance(bal: BalanceInfo) {
    this.freeRemaining = bal.free_remaining;
    this.coinBalanceMicro = bal.coin_balance_microdollars;
    this.tier = bal.tier === "paid" ? "paid" : "free";
    // Offer is replaced every time (it can be retuned or closed server-side); the GRANT
    // is latched, because it is reported once and losing it loses the only moment the
    // user is told the coins arrived.
    this.promoOffer = bal.promo_offer ?? null;
    this.purchased = bal.purchased ?? null;
    if ((bal.promo_coins_granted ?? 0) > 0) {
      this.promoJustGranted = bal.promo_coins_granted!;
    }
  }

  /** The confirmation has been shown; stop showing it. */
  clearPromoGranted() {
    this.promoJustGranted = 0;
  }

  /** Relay per-request header X-Free-Remaining (backend `balance_update` event). */
  applyFreeRemaining(n: number) {
    this.freeRemaining = n;
  }

  /**
   * Relay per-request header X-Coin-Balance (backend `coin_balance_update`
   * event). Only paid requests carry it, so it also proves the account is paid.
   */
  applyCoinBalance(micro: number) {
    this.coinBalanceMicro = micro;
    this.tier = "paid";
  }

  /** Backend `trial_exhausted` event — the relay refused for used-up free quota. */
  markFreeExhausted() {
    this.freeRemaining = 0;
  }

  /**
   * Re-fetch from the relay and apply. Returns whether the fetch succeeded.
   * `invoker` exists for the cold-start path (App.svelte's invokeReady retries
   * while Rust setup() is still registering state); defaults to plain invoke.
   */
  async refresh(
    invoker: <T>(cmd: string) => Promise<T> = invoke as <T>(cmd: string) => Promise<T>,
  ): Promise<boolean> {
    try {
      const bal = await invoker<BalanceInfo>("get_balance");
      this.applyBalance(bal);
      return true;
    } catch (_) {
      return false;
    }
  }
}

/** The app-wide billing state. Import and read; mutate only via its methods. */
export const billing = new Billing();
