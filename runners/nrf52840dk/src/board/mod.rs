//! Board glue: trussed UserInterface + Syscall (shared); per-board pin
//! defs + HAL handles live in [`dk`] / [`solo`] (compiled in via the
//! `board-dk` / `board-solo` / `board-apr` Cargo feature, mutually exclusive).
//!
//! Buttons and the user-presence LED live in the `user_presence` task, not the
//! `UserInterface`: `poll_buttons` latches a gesture and `refresh_up_led`
//! lights the LED while a sign or FIDO op waits for presence. The task preempts
//! the trussed service, which blocks during the wait.

#[cfg(feature = "board-dk")]
pub mod dk;
#[cfg(feature = "board-dk")]
pub use dk::{init, Buttons, Leds};

#[cfg(feature = "board-solo")]
pub mod solo;
#[cfg(feature = "board-solo")]
pub use solo::{init, Buttons, Leds};

#[cfg(feature = "board-apr")]
pub mod apr;
#[cfg(feature = "board-apr")]
pub use apr::{init, Buttons, Leds};

#[cfg(any(
    all(feature = "board-dk", feature = "board-solo"),
    all(feature = "board-dk", feature = "board-apr"),
    all(feature = "board-solo", feature = "board-apr"),
))]
compile_error!("`board-dk`, `board-solo` and `board-apr` are mutually exclusive — pick one");

#[cfg(not(any(feature = "board-dk", feature = "board-solo", feature = "board-apr")))]
compile_error!("enable one of `board-dk` / `board-solo` / `board-apr` (default = `board-dk`)");

use core::time::Duration;
use cortex_m::peripheral::SCB;
use trussed::types::ui;
use trussed_core::types::{consent, reboot};

#[derive(Default)]
pub struct Syscall;

impl trussed::platform::Syscall for Syscall {
    #[inline]
    fn syscall(&mut self) {
        rtic::pend(nrf52840_pac::Interrupt::SWI0_EGU0);
    }
}

// ── Gesture detector (shared, board-agnostic) ────────────────────────────────
//
// Per-board `Buttons` exposes three primitive signals — left, right,
// explicit_deny. The detector commits a gesture on RELEASE so it can
// distinguish "single press → approve" from "both held → deny".
// Explicit-deny fires immediately on press, debounced one-shot.

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Gesture {
    None,
    Approve,
    Deny,
}

const DEBOUNCE_MS: u32 = 30;

pub struct GestureDetector {
    pending_started_ms: Option<u32>,
    both_seen: bool,
    last_explicit_deny: bool,
}

impl Default for GestureDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl GestureDetector {
    pub const fn new() -> Self {
        Self {
            pending_started_ms: None,
            both_seen: false,
            last_explicit_deny: false,
        }
    }

    pub fn poll(&mut self, left: bool, right: bool, explicit_deny: bool, now_ms: u32) -> Gesture {
        if explicit_deny && !self.last_explicit_deny {
            self.last_explicit_deny = true;
            self.pending_started_ms = None;
            self.both_seen = false;
            return Gesture::Deny;
        }
        if !explicit_deny {
            self.last_explicit_deny = false;
        }

        match (left, right) {
            (false, false) => {
                let result = match self.pending_started_ms {
                    Some(start) if now_ms.wrapping_sub(start) >= DEBOUNCE_MS => {
                        if self.both_seen {
                            Gesture::Deny
                        } else {
                            Gesture::Approve
                        }
                    }
                    _ => Gesture::None,
                };
                self.pending_started_ms = None;
                self.both_seen = false;
                result
            }
            (l, r) => {
                if self.pending_started_ms.is_none() {
                    self.pending_started_ms = Some(now_ms);
                }
                if l && r {
                    self.both_seen = true;
                }
                Gesture::None
            }
        }
    }
}

// ── Latched button-gesture global ────────────────────────────────────────────
//
// The buttons live outside trussed's `UserInterface`: the `user_presence` task polls them
// via `poll_buttons` and latches any committed Approve/Deny here. Both
// consumers — `check_user_presence` (FIDO, called from trussed's UP loop) and
// `confirm_user_present_non_blocking` (wallet) — drain it via `take_gesture`
// (one-shot consume). They never run concurrently (one consent at a time), so a
// single latch is enough.

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const GESTURE_NONE: u8 = 0;
const GESTURE_APPROVE: u8 = 1;
const GESTURE_DENY: u8 = 2;

static BUTTON_GESTURE: AtomicU8 = AtomicU8::new(GESTURE_NONE);

/// Latch a committed gesture. A fresh Approve/Deny replaces whatever is there;
/// a `None` never overwrites an un-consumed Approve/Deny (so a gesture survives
/// until a consumer drains it).
fn latch_gesture(g: Gesture) {
    match g {
        Gesture::Approve => BUTTON_GESTURE.store(GESTURE_APPROVE, Ordering::Release),
        Gesture::Deny => BUTTON_GESTURE.store(GESTURE_DENY, Ordering::Release),
        Gesture::None => {}
    }
}

/// One-shot consume: read the latched gesture and reset to None.
fn take_gesture() -> Gesture {
    match BUTTON_GESTURE.swap(GESTURE_NONE, Ordering::AcqRel) {
        GESTURE_APPROVE => Gesture::Approve,
        GESTURE_DENY => Gesture::Deny,
        _ => Gesture::None,
    }
}

// ── Shared user-presence INPUT read ──────────────────────────────────────────
//
// The single place that reads the idle-reachable presence inputs (the test
// UP_CONTROL override, the NFC field, and the latched button gesture). Both the
// blocking trussed `check_user_presence` and the non-blocking
// `confirm_user_present_non_blocking` wrap this; neither touches the LED — the
// `user_presence` task owns that (`refresh_up_led`).
enum Presence {
    Grant(consent::Level),
    Deny,
    Pending,
}

fn read_presence() -> Presence {
    #[cfg(feature = "test-up-control")]
    {
        let val = unsafe { core::ptr::read_volatile(&raw const UP_CONTROL) };
        match val {
            1 => {
                unsafe { core::ptr::write_volatile(&raw mut UP_CONTROL, 0) };
                return Presence::Grant(consent::Level::Normal);
            }
            2 => {
                unsafe { core::ptr::write_volatile(&raw mut UP_CONTROL, 0) };
                return Presence::Grant(consent::Level::Strong);
            }
            129 => return Presence::Grant(consent::Level::Normal),
            130 => return Presence::Grant(consent::Level::Strong),
            128 => return Presence::Pending, // deny-sticky = keep waiting
            0 => {}                          // fall through
            _ => return Presence::Pending,
        }
    }
    if crate::nfct::field_on() && !ndef_app::has_override() {
        return Presence::Grant(consent::Level::Normal);
    }
    match take_gesture() {
        Gesture::Approve => Presence::Grant(consent::Level::Normal),
        Gesture::Deny => Presence::Deny,
        Gesture::None => Presence::Pending,
    }
}

/// Poll the buttons and latch any committed Approve/Deny. Only does so while something
/// waits for user presence, because a cap-touch read can take ~23 ms.
pub fn poll_buttons(buttons: &Buttons, gesture: &mut GestureDetector, now_ms: u32) {
    if !is_waiting() {
        *gesture = GestureDetector::new();
        return;
    }
    latch_gesture(gesture.poll(
        buttons.left(),
        buttons.right(),
        buttons.explicit_deny(),
        now_ms,
    ));
}

// ── Wallet consent: runner-driven, non-blocking user-presence ────────────────
//
// A wallet sign arms `wallet_app::consent` (request) and polls the result. The
// idle loop calls `confirm_user_present_non_blocking(now_ms)` once per pass to fill the result — the
// idle-reachable inputs (the monotonic clock + the NFC field) live here, not in
// the wallet. This is the non-blocking analogue of `check_user_presence` for
// the wallet path only (FIDO keeps using `check_user_presence`).
//
// A button gesture latched by `poll_buttons` is consumed here too: an
// Approve grants, a Deny times out (same global as `check_user_presence`).
#[cfg(feature = "wallet")]
pub fn confirm_user_present_non_blocking(now_ms: u32) {
    use wallet_app::consent;

    // No sign waiting — reset the start sentinel so the next request re-arms.
    if !consent::is_up_requested() {
        CONSENT_START.store(u32::MAX, core::sync::atomic::Ordering::Relaxed);
        return;
    }

    // Record the first-seen instant (sentinel u32::MAX = not yet started).
    let start = match CONSENT_START.compare_exchange(
        u32::MAX,
        now_ms,
        core::sync::atomic::Ordering::Relaxed,
        core::sync::atomic::Ordering::Relaxed,
    ) {
        Ok(_) => now_ms,
        Err(existing) => existing,
    };

    match read_presence() {
        Presence::Grant(_) => consent::set_up_result(consent::GRANTED),
        Presence::Deny => consent::set_up_result(consent::TIMED_OUT),
        Presence::Pending => {
            // 30 s budget (wrapping compare).
            if now_ms.wrapping_sub(start) > 30_000 {
                consent::set_up_result(consent::TIMED_OUT);
            } else {
                consent::set_up_result(consent::WAITING);
            }
        }
    }
}

/// First-seen `now_ms` of the in-flight wallet consent request; `u32::MAX` =
/// none in flight (sentinel).
#[cfg(feature = "wallet")]
static CONSENT_START: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

// ── Test hook: probe-rs-driven user-presence override ───────────────────────
//
// Value semantics match `runners/pc/tests/support/up.rs`:
//   0   = no override (fall through to real button polling)
//   1   = approve once (Normal), consumed after one read
//   2   = approve once (Strong), consumed after one read
//   128 = deny sticky (every check returns None until reset to 0)
//   129 = approve sticky (every check returns Normal until reset to 0)
//
// Placed in `.uninit` with `no_mangle` so its address is stable and
// discoverable via the ELF symbol table. NEVER enable this feature on
// firmware shipped to users — it bypasses the real consent gate.
#[cfg(feature = "test-up-control")]
#[unsafe(link_section = ".uninit")]
#[unsafe(no_mangle)]
pub static mut UP_CONTROL: u8 = 0;

// ── UP-indicator LED ─────────────────────────────────────────────────────────
//
// The `user_presence` task owns the `Leds` and drives the "waiting for user presence"
// LED, ORing two sources: trussed's status (`UI_WAITING`, set in
// `set_status` for FIDO) and a wallet sign waiting
// (`wallet_app::consent::is_up_requested()`). It lives here, not in
// `UserInterface`, because a wallet sign waits via the runner-driven signal and
// never reaches trussed's `set_status`.

/// True when trussed wants the UP indicator on (set in `set_status`).
static UI_WAITING: AtomicBool = AtomicBool::new(false);

/// True while trussed (`UI_WAITING`) or a wallet sign (`is_up_requested`) waits for
/// user presence.
pub fn is_waiting() -> bool {
    UI_WAITING.load(Ordering::Relaxed) || {
        #[cfg(feature = "wallet")]
        {
            wallet_app::consent::is_up_requested()
        }
        #[cfg(not(feature = "wallet"))]
        {
            false
        }
    }
}

/// UP-LED refresh: on while waiting for user presence.
pub fn refresh_up_led(leds: &mut Leds) {
    leds.set_brightness(if is_waiting() { 255 } else { 0 });
}

// ── Trussed UserInterface ────────────────────────────────────────────────────

pub struct UserInterface {
    status: ui::Status,
}

impl Default for UserInterface {
    fn default() -> Self {
        Self::new()
    }
}

impl UserInterface {
    pub fn new() -> Self {
        Self {
            status: ui::Status::Idle,
        }
    }
}

impl trussed::platform::UserInterface for UserInterface {
    fn check_user_presence(&mut self) -> consent::Level {
        match read_presence() {
            Presence::Grant(level) => level,
            Presence::Deny => {
                // ctaphid-dispatch sets the active app's InterruptFlag
                // to Working before calling us, so the CAS in interrupt()
                // succeeds and trussed's UP loop bails on the next iter.
                crate::types::interrupt_all_apps();
                consent::Level::None
            }
            Presence::Pending => consent::Level::None,
        }
    }

    fn set_status(&mut self, status: ui::Status) {
        self.status = status;
        let waiting = matches!(status, ui::Status::WaitingForUserPresence);
        if waiting {
            // A gesture from before the request is no consent.
            take_gesture();
        }
        // Makes the `user_presence` task poll the buttons and light the LED.
        UI_WAITING.store(waiting, Ordering::Release);
    }

    fn status(&self) -> ui::Status {
        self.status
    }

    fn refresh(&mut self) {}

    fn uptime(&mut self) -> Duration {
        // Read RTIC SysTick monotonic — 64-bit ms count, doesn't wrap.
        // Was DWT cycle counter (32-bit, wraps at ~67 s). Trussed's UP loop
        // computes `nowtime - starttime` which panicked on wrap.
        use rtic_monotonics::Monotonic;
        let now = crate::app::Mono::now();
        Duration::from_millis(u64::from(now.duration_since_epoch().to_millis()))
    }

    fn reboot(&mut self, _to: reboot::To) -> ! {
        SCB::sys_reset()
    }

    fn wink(&mut self, _: Duration) {}
}
