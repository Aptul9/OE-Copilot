//! The far end renegotiating the media of a call: one negotiation in flight at a time, an answer for a new peer kept as
//! the pending attempt until Teams acknowledges it, and the doubt that a bare `retargetCompletion` leaves once an
//! answered attempt was dropped. No I/O: the worker feeds it events and acts on
//! what it returns.

/// What to do with an offer of the far end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Answer on the peer that carries the call, or on the next peer when it holds an answer.
    AnswerSame { id: u64, on_next: bool },
    /// Answer on a new peer connection, the pending attempt.
    AnswerNew { id: u64 },
    /// Refuse with the glare reply.
    RejectGlare,
}

/// What a `retargetCompletion` means for the pending attempt.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// The next peer takes over the call.
    Promote { id: u64 },
    /// The pending attempt failed: close the next peer.
    Drop(String),
    /// Nothing changes; the reason is for the report.
    Keep(String),
}

#[derive(Debug)]
struct Attempt {
    id: u64,
    tag: String,
    sent: bool,
    answered: bool,
    acked: bool,
}

/// The negotiation in flight: `next` when it runs on the next peer (the pending attempt or a re-offer after it).
#[derive(Debug)]
struct Flight {
    id: u64,
    next: bool,
}

/// The renegotiation state of one call.
#[derive(Debug, Default)]
pub struct Negotiator {
    last: u64,
    flight: Option<Flight>,
    pending: Option<Attempt>,
    /// an answered attempt was dropped: a bare completion cannot be told from its late one for the rest of the call
    doubt: bool,
}

impl Negotiator {
    /// An offer arrived; `ack_tag` is the tag of the acknowledgement link minted for its answer. The negotiation is in
    /// flight from here until `finished` or `dropped`.
    pub fn on_offer(&mut self, new_offer: bool, escalation: bool, ack_tag: &str) -> Action {
        let new_peer = new_offer || escalation;
        if self.flight.is_some() || (new_peer && self.pending.is_some()) {
            return Action::RejectGlare;
        }
        self.last += 1;
        let id = self.last;
        if new_peer {
            self.flight = Some(Flight { id, next: true });
            self.pending = Some(Attempt { id, tag: ack_tag.into(), sent: false, answered: false, acked: false });
            return Action::AnswerNew { id };
        }
        let on_next = self.pending.as_ref().is_some_and(|p| p.answered);
        self.flight = Some(Flight { id, next: on_next });
        Action::AnswerSame { id, on_next }
    }

    /// The answer of `id` is about to be posted: from here a lost outcome leaves doubt.
    pub fn sent(&mut self, id: u64) {
        if let Some(p) = self.pending.as_mut().filter(|p| p.id == id) {
            p.sent = true;
        }
    }

    /// The negotiation `id` ended; false when the outcome is stale (dropped, repeated or not the one in flight).
    pub fn finished(&mut self, id: u64, ok: bool) -> bool {
        if self.flight.as_ref().is_none_or(|f| f.id != id) {
            return false;
        }
        self.flight = None;
        match self.pending.as_mut().filter(|p| p.id == id) {
            Some(p) if ok => p.answered = true,
            Some(_) => self.drop_pending(),
            None => {}
        }
        true
    }

    /// The `mediaAcknowledgement` with `tag` arrived; true only for the pending, answered attempt of that tag.
    pub fn acknowledged(&mut self, tag: &str) -> bool {
        match self.pending.as_mut().filter(|p| p.answered && p.tag == tag) {
            Some(p) => {
                p.acked = true;
                true
            }
            None => false,
        }
    }

    /// A `retargetCompletion` arrived. It names no attempt, so it counts only for the single acknowledged, answered
    /// attempt with an explicit code, and never after a dropped answered attempt, a failure code included. A success only
    /// hurries what `ready` finds anyway.
    pub fn retarget(&mut self, code: Option<i64>, next_connected: bool) -> Verdict {
        let Some(p) = self.pending.as_ref() else { return Verdict::Keep("no pending attempt".into()) };
        if self.doubt {
            return Verdict::Keep("ambiguous after a dropped attempt".into());
        }
        if !p.acked {
            return Verdict::Keep("not acknowledged".into());
        }
        match code {
            None => Verdict::Keep("no completion code".into()),
            Some(0) if next_connected => Verdict::Promote { id: p.id },
            Some(0) => Verdict::Keep("waiting for connection".into()),
            Some(n) => {
                self.drop_pending();
                Verdict::Drop(format!("code {n}"))
            }
        }
    }

    /// The attempt whose peer takes over: answered, connected and acknowledged. The acknowledgement is enough, and names its
    /// attempt: Teams reports a retarget complete to the two of a call, and says no more than that to who it moves to the
    /// mixer of a meeting. With the peer of the call gone (`alone`) the next one takes over without it.
    pub fn ready(&self, next_connected: bool, alone: bool) -> Option<u64> {
        let p = self.pending.as_ref()?;
        (next_connected && p.answered && (p.acked || alone)).then_some(p.id)
    }

    /// A timeout, an error or a hangup: the pending attempt and the negotiation in flight are void, and an answer that
    /// was sent leaves doubt.
    pub fn dropped(&mut self) {
        self.flight = None;
        self.drop_pending();
    }

    /// The next peer took over: it is the peer from now on.
    pub fn promoted(&mut self) {
        self.pending = None;
        if let Some(f) = self.flight.as_mut() {
            f.next = false;
        }
    }

    /// The pending attempt is gone whatever the reason: an answer that was sent leaves doubt, and a negotiation in flight
    /// on its peer is void.
    fn drop_pending(&mut self) {
        if let Some(p) = self.pending.take() {
            self.doubt |= p.sent;
            if self.flight.as_ref().is_some_and(|f| f.next) {
                self.flight = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_re_offer_is_answered_on_the_same_peer_and_a_second_outcome_is_stale() {
        let mut n = Negotiator::default();
        let Action::AnswerSame { id, on_next } = n.on_offer(false, false, "t1") else { panic!("same peer") };
        assert!(!on_next);
        assert!(n.finished(id, true));
        assert!(!n.finished(id, true), "the same outcome twice is stale");
    }

    #[test]
    fn an_offer_while_one_is_in_flight_is_glare_and_the_first_still_finishes() {
        let mut n = Negotiator::default();
        let Action::AnswerSame { id, .. } = n.on_offer(false, false, "t1") else { panic!() };
        assert_eq!(n.on_offer(false, false, "t2"), Action::RejectGlare);
        assert_eq!(n.on_offer(true, true, "t3"), Action::RejectGlare);
        assert!(n.finished(id, true));
        assert!(matches!(n.on_offer(false, false, "t4"), Action::AnswerSame { .. }));
    }

    #[test]
    fn a_second_escalation_while_a_next_peer_is_pending_is_glare_and_a_same_peer_offer_goes_to_the_next_peer() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id } = n.on_offer(true, true, "t1") else { panic!() };
        assert!(n.finished(id, true));
        assert_eq!(n.on_offer(true, true, "t2"), Action::RejectGlare);
        assert_eq!(n.on_offer(true, false, "t2"), Action::RejectGlare, "a new offer alone is a new peer too");
        assert_eq!(n.on_offer(false, true, "t2"), Action::RejectGlare, "so is an escalation alone");
        assert!(matches!(n.on_offer(false, false, "t3"), Action::AnswerSame { on_next: true, .. }));
    }

    #[test]
    fn a_failed_answer_clears_the_attempt_and_allows_a_new_one() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id } = n.on_offer(true, true, "t1") else { panic!() };
        assert!(n.finished(id, false));
        assert!(matches!(n.on_offer(true, true, "t2"), Action::AnswerNew { .. }));
        n.dropped();
        let Action::AnswerNew { id } = n.on_offer(true, false, "t3") else { panic!("a new offer alone") };
        assert!(n.finished(id, false));
        let Action::AnswerNew { id } = n.on_offer(false, true, "t4") else { panic!("an escalation alone") };
        assert!(n.finished(id, false));
    }

    #[test]
    fn only_the_acknowledgement_of_the_attempt_and_its_connection_promote() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id } = n.on_offer(true, true, "ab12cd34") else { panic!() };
        n.sent(id);
        assert!(n.finished(id, true));
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("not acknowledged".into()));
        assert_eq!(n.retarget(None, true), Verdict::Keep("not acknowledged".into()));
        assert!(!n.acknowledged("zzzzzzzz"), "another tag is not this attempt");
        assert_eq!(n.ready(true, false), None, "not acknowledged");
        assert_eq!(n.ready(true, true), Some(id), "the peer of the call is gone");
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("not acknowledged".into()));
        assert!(n.acknowledged("ab12cd34"));
        assert_eq!(n.ready(false, false), None, "not connected");
        assert_eq!(n.ready(true, false), Some(id), "the mixer of a meeting sends no completion");
        assert_eq!(n.retarget(None, true), Verdict::Keep("no completion code".into()));
        assert_eq!(n.retarget(Some(0), true), Verdict::Promote { id });
        n.promoted();
        assert!(!n.acknowledged("ab12cd34"), "a repeated acknowledgement after the swap is stale");
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("no pending attempt".into()));
        assert!(matches!(n.on_offer(false, false, "t9"), Action::AnswerSame { on_next: false, .. }), "after the swap the promoted peer is the peer");
    }

    #[test]
    fn a_completion_that_comes_before_the_connection_waits_for_it() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id } = n.on_offer(true, true, "ab12cd34") else { panic!() };
        n.sent(id);
        n.finished(id, true);
        n.acknowledged("ab12cd34");
        assert_eq!(n.retarget(None, false), Verdict::Keep("no completion code".into()));
        assert_eq!(n.retarget(Some(0), false), Verdict::Keep("waiting for connection".into()));
        assert_eq!(n.ready(false, false), None);
        assert_eq!(n.ready(true, false), Some(id));
    }

    #[test]
    fn an_attempt_dropped_before_its_answer_was_sent_leaves_no_doubt() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
        n.dropped();
        assert!(!n.finished(a, true), "the outcome of a dropped attempt is stale");
        assert!(!n.acknowledged("aaaaaaaa"));
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("no pending attempt".into()));
        let Action::AnswerNew { id: b } = n.on_offer(true, true, "bbbbbbbb") else { panic!("B") };
        n.sent(b);
        n.finished(b, true);
        n.acknowledged("bbbbbbbb");
        assert_eq!(n.retarget(Some(0), true), Verdict::Promote { id: b });
    }

    #[test]
    fn a_failure_code_drops_the_pending_attempt() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id } = n.on_offer(true, true, "ab12cd34") else { panic!() };
        n.sent(id);
        n.finished(id, true);
        n.acknowledged("ab12cd34");
        assert_eq!(n.retarget(Some(1), true), Verdict::Drop("code 1".into()));
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("no pending attempt".into()));
        for (late, label) in [(0, "a delayed success"), (1, "a duplicate failure")] {
            let mut n = Negotiator::default();
            let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
            n.sent(a);
            n.finished(a, true);
            n.acknowledged("aaaaaaaa");
            assert_eq!(n.retarget(Some(1), true), Verdict::Drop("code 1".into()));
            let Action::AnswerNew { id: b } = n.on_offer(true, true, "bbbbbbbb") else { panic!("B") };
            n.sent(b);
            n.finished(b, true);
            n.acknowledged("bbbbbbbb");
            assert_eq!(n.retarget(Some(late), true), Verdict::Keep("ambiguous after a dropped attempt".into()), "{label} is not B's");
            assert_eq!(n.ready(true, false), Some(b), "{label} leaves B to its own acknowledgement");
            assert_eq!(n.on_offer(true, true, "cccccccc"), Action::RejectGlare, "B is still pending after {label}");
        }
        let mut n = Negotiator::default();
        let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
        n.finished(a, true);
        n.acknowledged("aaaaaaaa");
        assert_eq!(n.retarget(Some(1), true), Verdict::Drop("code 1".into()));
        let Action::AnswerNew { id: b } = n.on_offer(true, true, "bbbbbbbb") else { panic!("B") };
        n.sent(b);
        n.finished(b, true);
        n.acknowledged("bbbbbbbb");
        assert_eq!(n.retarget(Some(0), true), Verdict::Promote { id: b }, "an attempt dropped before its answer was sent leaves no doubt");
        let mut n = Negotiator::default();
        let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
        n.sent(a);
        n.finished(a, true);
        n.acknowledged("aaaaaaaa");
        let Action::AnswerSame { id: s, on_next: true } = n.on_offer(false, false, "ssssssss") else { panic!("on the next peer") };
        assert_eq!(n.retarget(Some(1), true), Verdict::Drop("code 1".into()));
        assert!(!n.finished(s, true), "the outcome of a negotiation on the discarded peer is stale");
        assert!(matches!(n.on_offer(false, false, "tttttttt"), Action::AnswerSame { on_next: false, .. }), "nothing is in flight any more");
    }

    #[test]
    fn a_late_success_of_a_dropped_answered_attempt_cannot_promote_the_next_one() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
        n.sent(a);
        assert!(n.finished(a, true));
        assert!(n.acknowledged("aaaaaaaa"));
        n.dropped(); // A at its limit
        let Action::AnswerNew { id: b } = n.on_offer(true, true, "bbbbbbbb") else { panic!("B") };
        n.sent(b);
        assert!(n.finished(b, true));
        assert!(n.acknowledged("bbbbbbbb"));
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("ambiguous after a dropped attempt".into()), "A's late success is not B's");
        assert_eq!(n.ready(true, false), Some(b), "B's own acknowledgement counts");
        assert_eq!(n.on_offer(true, true, "cccccccc"), Action::RejectGlare, "B is still the pending attempt");
    }

    #[test]
    fn a_late_failure_of_a_dropped_answered_attempt_cannot_drop_the_next_one() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
        n.sent(a);
        n.finished(a, true);
        n.acknowledged("aaaaaaaa");
        n.dropped();
        let Action::AnswerNew { id: b } = n.on_offer(true, true, "bbbbbbbb") else { panic!("B") };
        n.sent(b);
        n.finished(b, true);
        n.acknowledged("bbbbbbbb");
        assert_eq!(n.retarget(Some(1), true), Verdict::Keep("ambiguous after a dropped attempt".into()), "A's late failure is not B's");
        assert_eq!(n.on_offer(true, true, "cccccccc"), Action::RejectGlare, "B was not dropped by it");
        n.dropped(); // B's own limit
        assert!(matches!(n.on_offer(true, true, "dddddddd"), Action::AnswerNew { .. }));
    }

    #[test]
    fn a_failed_post_of_an_answer_that_was_sent_keeps_the_doubt() {
        let mut n = Negotiator::default();
        let Action::AnswerNew { id: a } = n.on_offer(true, true, "aaaaaaaa") else { panic!("A") };
        n.sent(a);
        assert!(n.finished(a, false)); // the POST failed after it was started: Teams may still have seen it
        let Action::AnswerNew { id: b } = n.on_offer(true, true, "bbbbbbbb") else { panic!("B") };
        n.sent(b);
        n.finished(b, true);
        n.acknowledged("bbbbbbbb");
        assert_eq!(n.retarget(Some(0), true), Verdict::Keep("ambiguous after a dropped attempt".into()));
    }
}
