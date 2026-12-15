// Account identity + Account-tab view routing (S.2.1), shared between
// App.svelte (buyCoins' oauth_required redirect, the account_changed listener)
// and AccountPanel.svelte (the tab UI itself). Form fields and busy flags stay
// local to the panel — this store holds only what crosses that boundary.

import { invoke } from "@tauri-apps/api/core";

export type AccountInfo = { email: string | null; is_anonymous: boolean; providers: string[] };
/** Since v0.8.2 email sign-in is by code only: one email box (`signin`), one code box
 *  (`verify_code`), whether the email had an account or not. */
export type AccountView = "signin" | "verify_code" | "account";

class Account {
  info = $state<AccountInfo | null>(null);
  view = $state<AccountView>("signin");
  error = $state("");
  notice = $state("");

  /** Signed in with a real (non-anonymous) email account? */
  readonly signedIn = $derived(!!this.info && !this.info.is_anonymous && !!this.info.email);
  /** Signed in through Google: the panel points at Google's own security page. */
  readonly isGoogle = $derived(!!this.info && this.info.providers.includes("google"));

  /**
   * Fetch the current identity and pick the right Account view. Called when the
   * Account tab opens and on every `account_changed` event. Pass force=true from
   * a flow that has just *completed* (verify success) so it advances past the
   * don't-yank-the-user-out-of-a-multi-step-flow guard.
   */
  async load(force = false) {
    try {
      this.info = await invoke<AccountInfo>("get_account_info");
    } catch (_) {
      this.info = null;
    }
    if (!force && this.view === "verify_code") {
      return;
    }
    const next = this.signedIn ? "account" : "signin";
    // A notice raised while signed OUT ("Sign in to buy coins — use Google below…")
    // is stale the instant identity resolves to a real account, and it renders at
    // the top of the panel — directly above "Signed in as", contradicting it.
    // Reported live after a Google sign-in, whose only route back here is this
    // `account_changed` → load() path (the email flows clear it themselves).
    // Scoped to the TRANSITION so a notice set while already on the account view
    // is never clobbered.
    if (next === "account" && this.view !== "account") {
      this.error = "";
      this.notice = "";
    }
    this.view = next;
  }
}

/** The app-wide account identity/view state. */
export const account = new Account();
