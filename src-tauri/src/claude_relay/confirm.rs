//! Work proposed by a turn that read outside text waits here for the operator.
//! Only an app command and a spoken answer matched in code reach it; the model
//! has no tool or argument that does.

use super::sessions::CommandQueue;
use crate::voice_conversation::VoiceTicket;
use serde::Serialize;
use specta::Type;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

pub const EXPIRY: Duration = Duration::from_secs(120);

/// The link a proposal was made for. A relink gets a new queue, so it no longer
/// matches even under the same id and name.
#[derive(Clone)]
pub struct Target {
    pub id: String,
    pub name: String,
    pub queue: Arc<CommandQueue>,
}

#[derive(Clone)]
pub enum PendingAction {
    Send(Target),
    Replace(Target),
    Open {
        folder: PathBuf,
        resume: bool,
        /// Registry generation when proposed; clearing the links voids it.
        generation: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmKind {
    Send,
    Replace,
    Open,
}

/// What the panel shows. `task` is exactly the text that would be sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct ConfirmView {
    pub id: u32,
    pub kind: ConfirmKind,
    pub target: String,
    pub task: String,
    pub expires_in_ms: u32,
}

pub struct Pending {
    pub id: u32,
    pub action: PendingAction,
    pub task: String,
    expires: Instant,
    /// The call turn that was current when it was proposed.
    voice: Option<VoiceTicket>,
}

impl Pending {
    pub fn kind(&self) -> ConfirmKind {
        match self.action {
            PendingAction::Send(_) => ConfirmKind::Send,
            PendingAction::Replace(_) => ConfirmKind::Replace,
            PendingAction::Open { .. } => ConfirmKind::Open,
        }
    }

    pub fn target_name(&self) -> String {
        match &self.action {
            PendingAction::Send(t) | PendingAction::Replace(t) => t.name.clone(),
            PendingAction::Open { folder, .. } => folder.to_string_lossy().into_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Gone,
    Expired,
    Changed,
}

/// At most one proposal. A new one replaces it.
#[derive(Default)]
pub struct Confirmations {
    last_id: u32,
    pending: Option<Pending>,
}

impl Confirmations {
    pub fn propose(
        &mut self,
        action: PendingAction,
        task: String,
        voice: Option<VoiceTicket>,
        now: Instant,
    ) -> u32 {
        self.last_id = self.last_id.wrapping_add(1);
        self.pending = Some(Pending {
            id: self.last_id,
            action,
            task,
            expires: now + EXPIRY,
            voice,
        });
        self.last_id
    }

    pub fn current(&mut self, now: Instant) -> Option<&Pending> {
        if self.pending.as_ref().is_some_and(|p| now >= p.expires) {
            self.pending = None;
        }
        self.pending.as_ref()
    }

    pub fn view(&mut self, now: Instant) -> Option<ConfirmView> {
        self.current(now).map(|p| ConfirmView {
            id: p.id,
            kind: p.kind(),
            target: p.target_name(),
            task: p.task.clone(),
            expires_in_ms: p.expires.saturating_duration_since(now).as_millis() as u32,
        })
    }

    /// Consume the proposal the operator was looking at. A stale id or a task
    /// that differs from the stored one confirms nothing.
    pub fn take(&mut self, id: u32, task: &str, now: Instant) -> Result<Pending, Refusal> {
        let Some(pending) = self.pending.as_ref() else {
            return Err(Refusal::Gone);
        };
        if pending.id != id || pending.task != task {
            return Err(Refusal::Changed);
        }
        if now >= pending.expires {
            self.pending = None;
            return Err(Refusal::Expired);
        }
        self.pending.take().ok_or(Refusal::Gone)
    }

    /// The id and text a spoken answer from this utterance would refer to.
    ///
    /// The utterance must be a later turn of the same call than the one that
    /// proposed the work, so speech that started before the card appeared does
    /// not count, and it must not have overlapped the app's own voice.
    pub fn heard(
        &mut self,
        utterance: VoiceTicket,
        over_playback: bool,
        now: Instant,
    ) -> Option<(u32, String)> {
        let pending = self.current(now)?;
        let proposed = pending.voice?;
        (!over_playback && utterance.session == proposed.session && utterance.turn > proposed.turn)
            .then(|| (pending.id, pending.task.clone()))
    }

    pub fn cancel(&mut self, id: u32) -> bool {
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.pending = None;
            true
        } else {
            false
        }
    }

    /// Returns whether anything was showing.
    pub fn clear(&mut self) -> bool {
        self.pending.take().is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpokenAnswer {
    Yes,
    No,
}

/// The whole utterance must be one of these. "Yes, but change it" is not a yes.
pub fn spoken_answer(transcript: &str) -> Option<SpokenAnswer> {
    let words = transcript
        .to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match words.as_str() {
        "yes" | "yes send it" | "send it" | "yes confirm" | "confirm" => Some(SpokenAnswer::Yes),
        "no" | "cancel" | "no cancel" | "dont send it" | "do not send it" => Some(SpokenAnswer::No),
        _ => None,
    }
}

/// Invisible direction and tag characters could make the card read differently
/// from what is sent, so they never enter a proposal.
pub fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}')
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> PendingAction {
        PendingAction::Send(Target {
            id: "a".into(),
            name: "shop".into(),
            queue: Arc::default(),
        })
    }

    fn turn(turn: u32) -> VoiceTicket {
        VoiceTicket { session: 7, turn }
    }

    #[test]
    fn a_proposal_expires() {
        let now = Instant::now();
        let mut c = Confirmations::default();
        let id = c.propose(target(), "run".into(), None, now);
        assert_eq!(
            c.take(id, "run", now + EXPIRY).err(),
            Some(Refusal::Expired)
        );
        let id = c.propose(target(), "run".into(), None, now);
        assert!(c.view(now + EXPIRY).is_none());
        assert_eq!(c.take(id, "run", now).err(), Some(Refusal::Gone));
    }

    #[test]
    fn a_replaced_or_altered_proposal_needs_a_new_confirmation() {
        let now = Instant::now();
        let mut c = Confirmations::default();
        let first = c.propose(target(), "run tests".into(), None, now);
        let second = c.propose(target(), "delete tests".into(), None, now);
        assert_eq!(
            c.take(first, "run tests", now).err(),
            Some(Refusal::Changed)
        );
        assert_eq!(
            c.take(second, "run tests", now).err(),
            Some(Refusal::Changed)
        );
        assert!(c.take(second, "delete tests", now).is_ok());
        assert_eq!(
            c.take(second, "delete tests", now).err(),
            Some(Refusal::Gone)
        );
    }

    #[test]
    fn only_a_later_utterance_of_the_same_call_off_the_speakers_is_heard() {
        let now = Instant::now();
        let mut c = Confirmations::default();
        let id = c.propose(target(), "run".into(), Some(turn(4)), now);
        assert_eq!(c.heard(turn(4), false, now), None);
        assert_eq!(c.heard(turn(3), false, now), None);
        assert_eq!(c.heard(turn(5), true, now), None);
        assert_eq!(
            c.heard(
                VoiceTicket {
                    session: 8,
                    turn: 9
                },
                false,
                now
            ),
            None
        );
        assert_eq!(c.heard(turn(5), false, now), Some((id, "run".into())));
        // A proposal made outside a call takes no spoken answer.
        c.propose(target(), "run".into(), None, now);
        assert_eq!(c.heard(turn(5), false, now), None);
    }

    #[test]
    fn only_the_short_list_counts_as_a_spoken_answer() {
        for yes in ["Yes.", " yes, send it! ", "Send it", "Confirm."] {
            assert_eq!(spoken_answer(yes), Some(SpokenAnswer::Yes), "{yes}");
        }
        for no in ["No.", "Cancel", "Don't send it."] {
            assert_eq!(spoken_answer(no), Some(SpokenAnswer::No), "{no}");
        }
        for other in [
            "",
            "yes but only the lint",
            "say yes",
            "yesterday",
            "I said yes to them",
            "yes yes push it",
        ] {
            assert_eq!(spoken_answer(other), None, "{other}");
        }
    }

    #[test]
    fn hidden_direction_and_tag_characters_are_removed() {
        assert_eq!(visible("ls \u{202E}fr- mr\u{E0041}"), "ls fr- mr");
        // Joiners that shape real words and emoji stay.
        assert_eq!(visible("a\u{200C}b\u{200D}"), "a\u{200C}b\u{200D}");
    }
}
