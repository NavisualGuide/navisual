//! Keep-warm — hold an active UIA event subscription on the target window so apps that build
//! their accessibility tree **lazily** keep it built for our locator.
//!
//! Some apps (Qt — VLC confirmed; and Chromium past its ~30 s auto-disable) only expose their
//! a11y tree while an *active assistive-technology client* is connected. Accessibility Insights is
//! such a client — which is why it sees VLC's menu while our one-shot UIA queries return 0
//! candidates. Registering a `StructureChanged` handler IS an active AT connection, so it makes the
//! app build and keep its tree. The handler itself is a no-op; we only want the live subscription.
//!
//! A single dedicated **MTA** thread owns the `UIAutomation` instance and the current registration
//! (so the COM objects aren't dropped) and re-targets it when the focused app changes. MTA means
//! OUTOFCONTEXT events arrive on UIA worker threads — no message pump is needed; this thread just
//! blocks waiting for re-target commands.
//!
//! **No subscription while a window of ours raises UIA events.** A Windows dialog Navisual opens
//! (the 📎 file picker, the export folder picker) runs in this process and is a UIA provider: on
//! creation it raises a burst of StructureChanged events. On 2026-12-09 the idle release below
//! removed the handler at the moment the founder pressed 📎; the removal waited for the
//! in-flight events and the dialog's thread waited on the removal (both stacks read from the
//! live process: `RemoveStructureChangedEventHandler` against `UiaRaiseStructureChangedEvent`
//! under `DialogBoxIndirectParamW`). The dialog never painted and the panel, its owner, stayed
//! disabled. So [`hold`] drops the subscription *before* such a dialog opens and keeps it off
//! until the dialog is gone; the next guidance request subscribes again.

#[cfg(windows)]
mod imp {
    use parking_lot::Mutex;
    use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
    use std::sync::OnceLock;
    use std::time::Duration;
    use uiautomation::events::{
        CustomStructureChangedEventHandlerFn, UIStructureChangeEventHandler,
    };
    use uiautomation::types::TreeScope;
    use uiautomation::{UIAutomation, UIElement};
    use windows::Win32::Foundation::HWND;

    enum Cmd {
        Warm(usize),
        /// Drop the subscription now and say when it is gone ([`hold`]).
        Release(Sender<()>),
    }

    /// Holds in force ([`hold`]): while above 0 nothing is subscribed.
    static HELD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// No subscription while this lives: taken around a Windows dialog of our own.
    pub struct Hold(());

    impl Drop for Hold {
        fn drop(&mut self) {
            HELD.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Drop the subscription and keep it off until the returned guard is dropped. Waits for the
    /// removal (at most 3 s: a removal that hangs must not keep the dialog from opening).
    pub fn hold() -> Hold {
        HELD.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(tx) = TX.get() {
            let (ack, done) = channel::<()>();
            if tx.lock().send(Cmd::Release(ack)).is_ok() && done.recv_timeout(Duration::from_secs(3)).is_err() {
                log::warn!("keepwarm: release before a dialog of ours did not finish in 3 s");
            }
        }
        Hold(())
    }

    fn held() -> bool {
        HELD.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    static TX: OnceLock<Mutex<Sender<Cmd>>> = OnceLock::new();

    /// The window we currently hold a live subscription on, 0 for none. Mirrors the thread's
    /// `current` so callers can ask *without* messaging the thread (which would deadlock the
    /// diagnostics path: it runs on the same blocking pool the thread can be waiting on).
    /// Written by the thread only, at the two points `current` changes — so it can lag a
    /// subscribe by microseconds but never reports a subscription that was never made.
    static WARMED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Which hwnd, if any, is currently kept warm. Diagnostic only — used to test whether an
    /// active AT subscription correlates with slow enumeration on the same window.
    pub fn warmed_hwnd() -> Option<usize> {
        match WARMED.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            h => Some(h),
        }
    }

    /// Release the subscription after this long with no `warm()` call — i.e. guidance stopped (the
    /// user switched to another app / went idle). Active guidance refreshes it on every request, so
    /// this fires only once the user has genuinely moved on; the next guide re-subscribes. This is
    /// the app-switch cleanup, minus the churn of reacting to every transient focus change.
    const IDLE_RELEASE: Duration = Duration::from_secs(120);

    /// Keep the a11y tree of `hwnd` warm (idempotent; re-targets off the previous window). Cheap —
    /// just sends to the keep-warm thread, which it starts on first use.
    pub fn warm(hwnd: usize) {
        if hwnd == 0 {
            return;
        }
        let tx = TX.get_or_init(|| Mutex::new(start_thread()));
        let _ = tx.lock().send(Cmd::Warm(hwnd));
    }

    fn start_thread() -> Sender<Cmd> {
        let (tx, rx) = channel::<Cmd>();
        let spawned = std::thread::Builder::new()
            .name("a11y-keepwarm".into())
            .spawn(move || {
                // UIAutomation::new() does CoInitializeEx(MTA); on MTA, OUTOFCONTEXT events are
                // delivered on UIA worker threads, so no message loop is needed here. This thread
                // exists only to OWN the automation + the live registration for the process'
                // lifetime (dropping them would tear down the subscription).
                let automation = match UIAutomation::new() {
                    Ok(a) => a,
                    Err(e) => {
                        log::warn!("keepwarm: UIAutomation init failed: {e}");
                        return;
                    }
                };
                let mut current: Option<(usize, UIElement, UIStructureChangeEventHandler)> = None;

                loop {
                    match rx.recv_timeout(IDLE_RELEASE) {
                        Ok(Cmd::Release(ack)) => {
                            if let Some((hwnd, el, h)) = current.take() {
                                let _ = automation.remove_structure_changed_event_handler(&el, &h);
                                WARMED.store(0, std::sync::atomic::Ordering::Relaxed);
                                log::info!("keepwarm: released {hwnd:#x} (a dialog of ours opens)");
                            }
                            let _ = ack.send(());
                        }
                        Ok(Cmd::Warm(_)) if held() => {
                            log::info!("keepwarm: not subscribing while a dialog of ours is open");
                        }
                        Ok(Cmd::Warm(hwnd)) => {
                            if current.as_ref().map(|(h, _, _)| *h) == Some(hwnd) {
                                continue; // already subscribed to this window
                            }
                            if let Some((_, el, h)) = current.take() {
                                let _ = automation.remove_structure_changed_event_handler(&el, &h);
                            }
                            let raw = HWND(hwnd as *mut core::ffi::c_void);
                            let Ok(el) = automation.element_from_handle(raw.into()) else {
                                continue;
                            };
                            // No-op handler — we want the active subscription, not the events.
                            let cb: Box<CustomStructureChangedEventHandlerFn> =
                                Box::new(|_, _, _| Ok(()));
                            let handler: UIStructureChangeEventHandler = cb.into();
                            match automation.add_structure_changed_event_handler(
                                &el,
                                TreeScope::Subtree,
                                None,
                                &handler,
                            ) {
                                Ok(()) => {
                                    log::info!("keepwarm: subscribed {hwnd:#x}");
                                    WARMED.store(hwnd, std::sync::atomic::Ordering::Relaxed);
                                    current = Some((hwnd, el, handler));
                                }
                                Err(e) => log::warn!("keepwarm: subscribe {hwnd:#x} failed: {e}"),
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            // Guidance stopped — release so we don't keep an idle app's tree built.
                            if let Some((hwnd, el, h)) = current.take() {
                                let _ = automation.remove_structure_changed_event_handler(&el, &h);
                                WARMED.store(0, std::sync::atomic::Ordering::Relaxed);
                                log::info!("keepwarm: released {hwnd:#x} (idle)");
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        if spawned.is_err() {
            log::warn!("keepwarm: failed to spawn thread");
        }
        tx
    }
}

#[cfg(windows)]
pub fn warm(hwnd: usize) {
    imp::warm(hwnd);
}

#[cfg(not(windows))]
pub fn warm(_hwnd: usize) {}

/// See [`imp::hold`]: no subscription while a Windows dialog of ours is open.
#[cfg(windows)]
pub fn hold() -> imp::Hold {
    imp::hold()
}

#[cfg(windows)]
pub fn warmed_hwnd() -> Option<usize> {
    imp::warmed_hwnd()
}

#[cfg(not(windows))]
pub fn warmed_hwnd() -> Option<usize> {
    None
}
