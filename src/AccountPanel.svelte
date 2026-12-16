<script lang="ts">
  // Settings → Account tab body (S.2.1), extracted from App.svelte
  // (componentization pass, 2026-07-13). Identity + view routing live in the
  // account store (App's buyCoins oauth_required redirect and the
  // account_changed listener write it too); form fields and busy flags are
  // local — nothing outside this panel ever needs them.
  import { invoke } from "@tauri-apps/api/core";
  import { account } from "./lib/account.svelte";
  import { billing } from "./lib/billing.svelte";
  import PromoOffer from "./PromoOffer.svelte";
  import BillingPanel from "./BillingPanel.svelte";
  import { t } from "./lib/i18n.svelte";
  import type { MessageKey } from "./locales/en";

  let {
    provider,
    onBuy,
    onRefreshBalance,
    onSignedOut,
  }: {
    /** Active AI provider — billing only spends on `managed`, so the panel says so. */
    provider: string;
    onBuy: (amount: number) => Promise<void>;
    onRefreshBalance: () => Promise<void>;
    /** Lets App post the "Signed out — you're back on the free tier." history line. */
    onSignedOut: () => void;
  } = $props();

  /**
   * Billing lives on this tab (merged 2026-09-06 — coins belong to an account, and
   * the two were already handing off to each other: buying while signed out used to
   * switch tabs mid-click, set the sign-in view, and make you press Buy again).
   *
   * Shown on the two RESTING views only. `signin` counts: an anonymous user lands
   * there, and they are exactly who the "N left" / "Free tier" header chips bring
   * here — hiding their remaining-request count and the top-up entry behind a
   * sign-in they have not done yet would be the regression this merge exists to
   * avoid. On `signin` the form sits above billing, so the old bounce is now just
   * scrolling up.
   *
   * Hidden mid-flow (verify_code): a checkout
   * button under an OTP field is a trap, since checkout needs a signed-in account
   * and would either fail or hijack the verification. Deliberately an INCLUSION
   * list — a future view added here shows no billing until it is listed, which is
   * the safe way to be wrong.
   */
  const showBilling = $derived(account.view === "account" || account.view === "signin");

  let acctEmail = $state("");
  let acctCode = $state(""); // the emailed code: 6 digits for a sign-in, 8 for a sign-up
  // What the code was sent for, as the backend decided: an email with an account gets
  // a sign-in code; one without is added to this anonymous user in place.
  let codeKind = $state<"sign_in" | "sign_up">("sign_in");
  let acctBusy = $state(false);
  let showDeleteConfirm = $state(false);

  function resetAcctFields() {
    acctCode = "";
    account.error = "";
    account.notice = "";
  }

  // The backend answers a failure it can name with a stable code (server.rs
  // `classify_auth_error`); anything else is GoTrue's own words, shown as they are.
  const AUTH_ERRORS: Record<string, MessageKey> = {
    email_code_wrong: "acct.err.codeWrong",
    email_code_too_soon: "acct.err.tooSoon",
    email_invalid: "acct.err.emailInvalid",
    email_google_only: "acct.err.googleOnly",
    already_signed_in: "acct.err.alreadySignedIn",
  };
  function authError(e: unknown): string {
    const raw = String(e);
    const key = AUTH_ERRORS[raw];
    return key ? t(key) : raw;
  }

  // One box for both cases: the backend finds out whether this email has an account.
  async function acctSendCode() {
    if (acctBusy) return;
    account.error = ""; account.notice = "";
    const email = acctEmail.trim();
    if (!email) { account.error = t("acct.msg.needEmail"); return; }
    acctBusy = true;
    try {
      codeKind = await invoke<"sign_in" | "sign_up">("send_email_code", { email });
      acctCode = "";
      account.notice = t(codeKind === "sign_in" ? "acct.msg.signInCodeSent" : "acct.msg.signUpCodeSent", { email });
      account.view = "verify_code";
    } catch (e) {
      account.error = authError(e);
    } finally {
      acctBusy = false;
    }
  }

  async function acctResend() {
    if (acctBusy) return;
    account.error = ""; account.notice = "";
    acctBusy = true;
    try {
      await invoke("resend_email_code", { email: acctEmail.trim(), kind: codeKind });
      account.notice = t("acct.msg.newCodeSent", { email: acctEmail.trim() });
    } catch (e) {
      account.error = authError(e);
    } finally {
      acctBusy = false;
    }
  }

  async function acctVerify() {
    if (acctBusy) return;
    account.error = "";
    if (acctCode.trim().length < 6) { account.error = t("acct.msg.needCode"); return; }
    acctBusy = true;
    try {
      await invoke("verify_email_code", { email: acctEmail.trim(), token: acctCode.trim(), kind: codeKind });
      resetAcctFields();
      await account.load(true); // flow complete → leave the code page for "account"
      await onRefreshBalance();
    } catch (e) {
      account.error = authError(e);
    } finally {
      acctBusy = false;
    }
  }

  async function acctSignOut() {
    if (acctBusy) return;
    acctBusy = true; account.error = "";
    try {
      await invoke("sign_out"); // backend re-signs anonymously (free quota is per-device)
      account.info = null;
      acctEmail = "";
      resetAcctFields();
      account.view = "signin";
      showDeleteConfirm = false;
      await account.load();
      await onRefreshBalance(); // re-derives billing.tier from the fresh anon session's real tier ('free')
      onSignedOut();
    } catch (e) {
      account.error = String(e);
    } finally {
      acctBusy = false;
    }
  }

  async function acctDeleteAccount() {
    if (acctBusy) return;
    acctBusy = true; account.error = "";
    try {
      await invoke("delete_account"); // backend re-signs anonymously (free quota is per-device)
      account.info = null;
      acctEmail = "";
      resetAcctFields();
      showDeleteConfirm = false;
      account.view = "signin";
      await account.load();
      await onRefreshBalance();
    } catch (e) {
      account.error = String(e);
      showDeleteConfirm = false;
    } finally {
      acctBusy = false;
    }
  }

  // Set while the user's own Cancel is in flight. `start_google_oauth` rejects when the
  // wait is dropped, and a rejection the user asked for is not an error to show them.
  let oauthCancelled = $state(false);

  async function acctGoogle() {
    if (billing.oauthPending) return;
    billing.oauthPending = true;
    oauthCancelled = false;
    account.error = "";
    // Any second-window notice belongs to the PREVIOUS attempt.
    account.notice = "";
    try {
      await invoke("start_google_oauth");
      await account.load();
      await onRefreshBalance();
    } catch (e) {
      if (!oauthCancelled) account.error = String(e);
    } finally {
      billing.oauthPending = false;
    }
  }

  // Without this the button is disabled for the full 240 s budget, and a network that
  // cannot reach accounts.google.com makes every attempt take exactly that long.
  async function acctGoogleCancel() {
    oauthCancelled = true;
    try {
      await invoke("cancel_google_oauth");
    } catch (_) {
      // Nothing was waiting; the finally in acctGoogle still clears the flag.
    }
  }
</script>

{#if account.error}<p class="setting-hint acct-error">⚠️ {account.error}</p>{/if}
{#if account.notice}<p class="setting-hint acct-notice">{account.notice}</p>{/if}

{#if account.view === "account"}
  <div class="setting-group">
    <span class="setting-label">{t("acct.signedInAs")}</span>
    <p class="setting-hint"><strong>{account.info?.email}</strong></p>
  </div>
  {#if billing.coins !== null && billing.coins > 0}
    <!-- The number itself is in the Billing section below now; what belongs up
         here beside the identity is which account owns it. -->
    <p class="setting-hint">{t("acct.coinsStayHere")}</p>
  {/if}

{:else if account.view === "signin"}
  <!-- Above the form on purpose: it is the reason to fill the form in. PromoOffer
       renders nothing when no campaign is live or the user is already signed in, so
       there is no condition to keep in sync here. -->
  <PromoOffer />
  <!-- One box for signing in and signing up (v0.8.2): there is no password, so the
       two differ only in what the backend does, and it finds that out itself. -->
  <p class="setting-hint">{t("acct.signInBlurb")}</p>
  <div class="setting-group">
    <label class="setting-label" for="acct-email">{t("common.email")}</label>
    <input id="acct-email" class="setting-input" type="email" autocomplete="email" bind:value={acctEmail}
      placeholder={t("common.emailPlaceholder")} onkeydown={(e) => { if (e.key === "Enter") acctSendCode(); }} />
  </div>
  <div class="setting-group" style="margin-top: 10px;">
    <button class="btn-primary" onclick={acctSendCode} disabled={acctBusy}>{acctBusy ? t("acct.sendingCode") : t("acct.sendCode")}</button>
  </div>
  <!-- An "or", not a bare rule. This button is a second way to do the thing
       above it, but a plain separator detached it from the sign-in block and
       glued it to the Billing heading below — which has its own separator, so
       the button sat orphaned between two rules and read as billing. Reported
       live 2026-09-10: "it is not clear if it is about account or billing". -->
  <div class="acct-or">{t("common.or")}</div>
  <button class="btn-ghost" onclick={acctGoogle} disabled={billing.oauthPending}>
    <!-- "Waiting for Google", not "Signing in": through both windows the app
         is idle and the user is the one being waited on. -->
    {billing.oauthPending ? t("acct.waitingGoogle") : t("acct.continueGoogle")}
  </button>
  {#if billing.oauthPending}
    <!-- Names the likely cause rather than just offering an escape. Where the consent
         page is unreachable this is the ONLY thing on screen for four minutes, and the
         email form above it is the way out that does work. -->
    <p class="setting-hint" style="margin-top: 6px;">
      {t("acct.googleUnreachable")}
      <button class="legal-link" onclick={acctGoogleCancel}>{t("common.cancel")}</button>
    </p>
  {/if}

{:else if account.view === "verify_code"}
  <div class="setting-group">
    <label class="setting-label" for="acct-code">{t("acct.verificationCode")}</label>
    <!-- maxlength 10: a sign-in code is 6 digits and a sign-up (email_change) code 8. -->
    <input id="acct-code" class="setting-input" inputmode="numeric" autocomplete="one-time-code" maxlength="10"
      bind:value={acctCode} placeholder={t("acct.codeFromEmail")} onkeydown={(e) => { if (e.key === "Enter") acctVerify(); }} />
  </div>
  <div class="setting-group" style="margin-top: 10px;">
    <button class="btn-primary" onclick={acctVerify} disabled={acctBusy}>
      {acctBusy ? t("acct.verifying") : codeKind === "sign_in" ? t("acct.signIn") : t("acct.verifyFinish")}
    </button>
  </div>
  <p class="setting-hint" style="margin-top: 8px;">{t("acct.codeHelp")}</p>
  <div class="acct-links">
    <button class="legal-link" onclick={acctResend} disabled={acctBusy}>{t("acct.resendCode")}</button>
    <button class="legal-link" onclick={() => { resetAcctFields(); account.view = "signin"; }}>{t("acct.otherEmail")}</button>
  </div>
{/if}

{#if showBilling}
  <hr class="acct-sep" />
  <p class="setting-label acct-billing-heading">{t("acct.billing")}</p>
  <BillingPanel {provider} {onBuy} {onRefreshBalance} />
{/if}

{#if account.view === "account"}
  <!-- Account actions and the danger zone sit AFTER billing so the destructive
       action stays the floor of the page. Before the 2026-09-06 merge these were
       the end of the tab; appending billing under them buried "Delete account"
       mid-page, directly above a Buy button. -->
  <div class="setting-group" style="margin-top: 12px;">
    <button class="btn-ghost" onclick={acctSignOut} disabled={acctBusy}>{t("acct.signOut")}</button>
  </div>

  <hr class="acct-sep" />
  {#if !showDeleteConfirm}
    <button class="legal-link acct-danger" onclick={() => { showDeleteConfirm = true; account.error = ""; }}>{t("acct.deleteAccount")}</button>
  {:else}
    <div class="setting-group">
      <p class="setting-hint acct-error">{t("acct.deleteWarning")}</p>
      <div style="display:flex; gap:8px; margin-top:8px;">
        <button class="btn-danger" onclick={acctDeleteAccount} disabled={acctBusy}>{acctBusy ? t("acct.deleting") : t("acct.deletePermanently")}</button>
        <button class="btn-ghost" onclick={() => (showDeleteConfirm = false)}>{t("common.cancel")}</button>
      </div>
    </div>
  {/if}
{/if}
