//! Consent gate for agent-triggered recordings (the agent bridge).
//!
//! Why this is not a file: the bridge's callers are other programs running as
//! the same user, so anything the user's account can write, a hostile program
//! can write too. The previous gate was `agent-consent.json` containing
//! `{"status":"granted"}`, which any such program could create before
//! connecting, skipping the dialog and borrowing the app's screen-recording
//! permission. Here the answer lives only in this process's memory, so it
//! cannot be forged from outside, and it is forgotten when the app quits.
//!
//! Three rules, all enforced by `Consent` and unit-tested below:
//! - A grant expires (`GRANT_TTL`); a refusal is not permanent
//!   (`DENY_COOLDOWN`), so a dismissed or failed dialog never locks the
//!   feature off for good and a hostile caller cannot spam dialogs.
//! - Screen and microphone are separate scopes: "record my screen" is not
//!   consent to listen to the room.
//! - Starts are rate-limited (`MAX_STARTS_PER_WINDOW`), so one grant cannot
//!   be turned into continuous recording by back-to-back sessions.
//!
//! Deliberately free of Tauri types so the policy can be tested on its own.

use std::time::{Duration, Instant};

/// How long an "Allow" lasts, at most. It never outlives the process.
pub const GRANT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a "Don't Allow" is remembered before the dialog may appear again.
pub const DENY_COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// Window over which agent starts are counted.
pub const START_WINDOW: Duration = Duration::from_secs(60 * 60);
/// Most agent recordings that may start in one `START_WINDOW`.
pub const MAX_STARTS_PER_WINDOW: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Screen,
    Microphone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// Consent is on record and unexpired.
    Granted,
    /// Nothing usable on record: show the dialog.
    AskUser,
    /// The user refused recently: answer "denied" without asking again.
    CoolingDown,
}

#[derive(Clone, Copy)]
struct Slot {
    granted: Option<Instant>,
    denied: Option<Instant>,
}

impl Slot {
    const fn new() -> Self {
        Slot { granted: None, denied: None }
    }
}

pub struct Consent {
    screen: Slot,
    mic: Slot,
    starts: Vec<Instant>,
}

impl Consent {
    pub const fn new() -> Self {
        Consent { screen: Slot::new(), mic: Slot::new(), starts: Vec::new() }
    }

    fn slot(&mut self, scope: Scope) -> &mut Slot {
        match scope {
            Scope::Screen => &mut self.screen,
            Scope::Microphone => &mut self.mic,
        }
    }

    /// Where consent for `scope` stands at `now`. Drops expired records.
    pub fn check(&mut self, scope: Scope, now: Instant) -> Check {
        let slot = self.slot(scope);
        if let Some(at) = slot.granted {
            if now.saturating_duration_since(at) < GRANT_TTL {
                return Check::Granted;
            }
            slot.granted = None;
        }
        if let Some(at) = slot.denied {
            if now.saturating_duration_since(at) < DENY_COOLDOWN {
                return Check::CoolingDown;
            }
            slot.denied = None;
        }
        Check::AskUser
    }

    /// Records what the user answered. The newest answer replaces the other.
    pub fn answer(&mut self, scope: Scope, allowed: bool, now: Instant) {
        let slot = self.slot(scope);
        if allowed {
            slot.granted = Some(now);
            slot.denied = None;
        } else {
            slot.denied = Some(now);
            slot.granted = None;
        }
    }

    /// Forgets every answer (for a future "Revoke" control in Settings).
    #[allow(dead_code)]
    pub fn revoke_all(&mut self) {
        self.screen = Slot::new();
        self.mic = Slot::new();
    }

    /// Counts one start. `Err(wait)` says how long until one is free again.
    pub fn note_start(&mut self, now: Instant) -> Result<(), Duration> {
        self.starts
            .retain(|at| now.saturating_duration_since(*at) < START_WINDOW);
        if self.starts.len() >= MAX_STARTS_PER_WINDOW {
            let oldest = self.starts[0];
            let wait = START_WINDOW.saturating_sub(now.saturating_duration_since(oldest));
            return Err(wait);
        }
        self.starts.push(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn nothing_on_record_means_ask() {
        let mut c = Consent::new();
        assert_eq!(c.check(Scope::Screen, Instant::now()), Check::AskUser);
    }

    #[test]
    fn a_grant_holds_then_expires() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        c.answer(Scope::Screen, true, t0);
        assert_eq!(c.check(Scope::Screen, at(t0, 60)), Check::Granted);
        assert_eq!(c.check(Scope::Screen, at(t0, GRANT_TTL.as_secs() - 1)), Check::Granted);
        assert_eq!(c.check(Scope::Screen, at(t0, GRANT_TTL.as_secs())), Check::AskUser);
    }

    #[test]
    fn a_refusal_is_not_permanent() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        c.answer(Scope::Screen, false, t0);
        assert_eq!(c.check(Scope::Screen, at(t0, 1)), Check::CoolingDown);
        assert_eq!(c.check(Scope::Screen, at(t0, DENY_COOLDOWN.as_secs())), Check::AskUser);
    }

    #[test]
    fn the_newest_answer_wins() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        c.answer(Scope::Screen, false, t0);
        c.answer(Scope::Screen, true, at(t0, 700));
        assert_eq!(c.check(Scope::Screen, at(t0, 701)), Check::Granted);
        c.answer(Scope::Screen, false, at(t0, 702));
        assert_eq!(c.check(Scope::Screen, at(t0, 703)), Check::CoolingDown);
    }

    /// The point of the separate scope: screen consent says nothing about the mic.
    #[test]
    fn screen_consent_does_not_cover_the_microphone() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        c.answer(Scope::Screen, true, t0);
        assert_eq!(c.check(Scope::Microphone, at(t0, 1)), Check::AskUser);
        c.answer(Scope::Microphone, false, at(t0, 2));
        assert_eq!(c.check(Scope::Screen, at(t0, 3)), Check::Granted);
        assert_eq!(c.check(Scope::Microphone, at(t0, 3)), Check::CoolingDown);
    }

    #[test]
    fn revoke_forgets_everything() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        c.answer(Scope::Screen, true, t0);
        c.answer(Scope::Microphone, true, t0);
        c.revoke_all();
        assert_eq!(c.check(Scope::Screen, at(t0, 1)), Check::AskUser);
        assert_eq!(c.check(Scope::Microphone, at(t0, 1)), Check::AskUser);
    }

    #[test]
    fn starts_are_rate_limited_and_recover() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        for i in 0..MAX_STARTS_PER_WINDOW as u64 {
            assert!(c.note_start(at(t0, i)).is_ok(), "start {i} should pass");
        }
        let wait = c.note_start(at(t0, 100)).unwrap_err();
        assert!(wait > Duration::ZERO && wait <= START_WINDOW);
        // Once the oldest start leaves the window, one more is allowed.
        assert!(c.note_start(at(t0, START_WINDOW.as_secs() + 1)).is_ok());
    }

    #[test]
    fn a_rejected_start_is_not_counted() {
        let (mut c, t0) = (Consent::new(), Instant::now());
        for i in 0..MAX_STARTS_PER_WINDOW as u64 {
            c.note_start(at(t0, i)).unwrap();
        }
        for _ in 0..50 {
            let _ = c.note_start(at(t0, 200));
        }
        assert!(c.note_start(at(t0, START_WINDOW.as_secs() + 1)).is_ok());
    }
}
