//! Where a recording is cut into pieces while it is spoken (ROADMAP R7.3): each finished piece goes
//! to whisper as the person goes on, so key-up waits only for the last one.
//!
//! The rule only reads the speech gate's finished voiced runs ([`super::trim`]), which never change
//! once made, so the cuts found while recording (checked after every 20 ms) are the cuts the whole
//! recording gives in one go: the bench and the daemon cut alike.

use super::MIN_VOICED;
use super::trim::VAD_FRAME_MS;
use crate::types::Millis;
use std::ops::Range;

/// A pause of [`PieceRule::pause`] after at least [`PieceRule::min_piece`] of recording ends a
/// piece; the cut sits in the middle of the pause, so each side keeps half of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PieceRule {
    pub pause: Millis,
    pub min_piece: Millis,
}

impl PieceRule {
    /// The rule that changed the fewest words against the whole-clip decode on the owner's
    /// History (bench of 2026-12-10, docs/research/bench-2026-12-10-streaming.md): shorter pauses
    /// cut more often and changed more words (500 ms: 34 for turbo, 800 ms: 7-12, 1200 ms: 1-2).
    pub const DEFAULT: Self = Self {
        pause: Millis(1200),
        min_piece: Millis(6000),
    };

    fn frames(ms: Millis) -> usize {
        usize::try_from(ms.0.div_ceil(VAD_FRAME_MS)).unwrap_or(usize::MAX)
    }
}

/// The cuts of one recording, found as the gate scores it. Frames are the gate's 16 ms frames.
#[derive(Debug, Clone)]
pub struct Splitter {
    pause: usize,
    min_piece: usize,
    min_voiced: usize,
    /// Where the piece in progress starts; `None` before the first frame of voice.
    start: Option<usize>,
    /// The first finished run not yet judged.
    next_run: usize,
    /// The first finished run inside the piece in progress.
    first_run: usize,
}

impl Splitter {
    #[must_use]
    pub fn new(rule: PieceRule) -> Self {
        Self {
            // A pause shorter than two frames would put the cut on the run's own edge.
            pause: PieceRule::frames(rule.pause).max(2),
            min_piece: PieceRule::frames(rule.min_piece).max(1),
            min_voiced: PieceRule::frames(MIN_VOICED),
            start: None,
            next_run: 0,
            first_run: 0,
        }
    }

    /// The next cut the gate's state decides, as a frame index, or `None` while nothing is decided.
    /// `first` is the first frame scored as voice (the first piece starts there), `runs` the
    /// finished voiced runs, `pending` the start of the run still going, `scored` the frames scored.
    /// A cut needs the pause after a run to reach [`PieceRule::pause`] (a run that starts sooner
    /// keeps the piece going), the piece to be [`PieceRule::min_piece`] long and to hold
    /// [`MIN_VOICED`] of speech, so the gate never calls the whole recording "nothing heard" after a
    /// piece went out.
    pub fn poll(
        &mut self,
        first: Option<usize>,
        runs: &[Range<usize>],
        pending: Option<usize>,
        scored: usize,
    ) -> Option<usize> {
        let start = *self.start.get_or_insert(first?);
        while let Some(run) = runs.get(self.next_run) {
            let gap_end = runs
                .get(self.next_run + 1)
                .map_or_else(|| pending.unwrap_or(scored), |next| next.start);
            let closed = self.next_run + 1 < runs.len() || gap_end - run.end >= self.pause;
            if !closed {
                return None;
            }
            self.next_run += 1;
            let cut = run.end + self.pause / 2;
            if gap_end - run.end < self.pause || cut - start < self.min_piece {
                continue;
            }
            let voiced: usize = runs[self.first_run..self.next_run]
                .iter()
                .map(ExactSizeIterator::len)
                .sum();
            if voiced < self.min_voiced {
                continue;
            }
            self.start = Some(cut);
            self.first_run = self.next_run;
            return Some(cut);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A gate-like run list from (voiced, silent) frame pairs after `lead` silent frames.
    fn runs_of(lead: usize, parts: &[(usize, usize)]) -> (Vec<Range<usize>>, usize) {
        let mut at = lead;
        let mut runs = Vec::new();
        for &(v, s) in parts {
            runs.push(at..at + v);
            at += v + s;
        }
        (runs, at)
    }

    /// Every cut of a finished recording, polled once at the end.
    fn cuts_at_end(rule: PieceRule, runs: &[Range<usize>], scored: usize) -> Vec<usize> {
        let mut s = Splitter::new(rule);
        let first = runs.first().map(|r| r.start);
        std::iter::from_fn(|| s.poll(first, runs, None, scored)).collect()
    }

    const RULE: PieceRule = PieceRule {
        pause: Millis(480),
        min_piece: Millis(1600),
    };

    /// Name, silent frames before, (voiced, silent) frame pairs, the cuts wanted.
    type Case = (
        &'static str,
        usize,
        &'static [(usize, usize)],
        &'static [usize],
    );

    #[test]
    fn audio_pieces_table() {
        // 480 ms is 30 frames, 1600 ms is 100 frames; the cut sits 15 frames into the pause.
        let cases: [Case; 6] = [
            ("one long phrase, no pause", 10, &[(400, 5)], &[]),
            ("pause too short", 10, &[(120, 29), (120, 20)], &[]),
            (
                "a pause after enough speech",
                10,
                &[(120, 30), (120, 20)],
                &[145],
            ),
            (
                "a pause too early keeps the piece",
                10,
                &[(50, 40), (80, 30), (60, 0)],
                &[195],
            ),
            (
                "each piece counts from the last cut",
                0,
                &[(110, 31), (40, 31), (70, 31), (30, 0)],
                &[125, 297],
            ),
            ("a trailing pause cuts too", 0, &[(120, 30)], &[135]),
        ];
        for (name, lead, parts, want) in cases {
            let (runs, scored) = runs_of(lead, parts);
            assert_eq!(cuts_at_end(RULE, &runs, scored), want, "{name}");
        }
    }

    #[test]
    fn audio_pieces_need_speech_and_voice() {
        // Nothing heard yet: no piece, whatever the length.
        let mut s = Splitter::new(RULE);
        assert_eq!(s.poll(None, &[], None, 10_000), None);
        // A long piece of nearly all silence holds too little speech to cut.
        let (runs, scored) = runs_of(0, &[(5, 200), (5, 40)]);
        assert_eq!(cuts_at_end(RULE, &runs, scored), Vec::<usize>::new());
        // A run still going at the pause's 30th frame is judged when it ends: here it is a
        // real run, so the gap was short and no cut.
        let mut s = Splitter::new(RULE);
        let run = 0..120;
        let runs = std::slice::from_ref(&run);
        assert_eq!(s.poll(Some(0), runs, Some(140), 160), None);
        let runs = [0..120, 140..200];
        assert_eq!(s.poll(Some(0), &runs, None, 220), None);
    }

    /// Gate-like scores: runs of voice and silence of random lengths.
    fn score_runs() -> impl Strategy<Value = Vec<(bool, usize)>> {
        prop::collection::vec((any::<bool>(), 1usize..80), 0..60)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Cuts found frame by frame while recording equal the cuts of the finished recording;
        /// the pieces cover it once, in order, and only the tail may be under the minimum.
        #[test]
        fn audio_pieces_stream_like_the_whole(
            parts in score_runs(),
            pause in 2u64..60,
            min in 1u64..300,
        ) {
            let rule = PieceRule { pause: Millis(pause * 16), min_piece: Millis(min * 16) };
            let mut gate = super::super::trim::Gate::new(crate::config::VadSensitivity::Normal);
            let mut live = Splitter::new(rule);
            let mut streamed = Vec::new();
            for (voice, n) in &parts {
                for _ in 0..*n {
                    gate.observe(if *voice { 0.9 } else { 0.1 });
                    let (first, runs, pending, scored) = gate.state();
                    while let Some(cut) = live.poll(first, runs, pending, scored) {
                        streamed.push(cut);
                    }
                }
            }
            let (first, runs, pending, scored) = gate.state();
            let mut once = Splitter::new(rule);
            let whole: Vec<usize> =
                std::iter::from_fn(|| once.poll(first, runs, pending, scored)).collect();
            prop_assert_eq!(&streamed, &whole);
            if let Some(start) = first {
                let mut edges = vec![start];
                edges.extend(&streamed);
                edges.push(scored);
                for (k, w) in edges.windows(2).enumerate() {
                    prop_assert!(w[0] < w[1] || (k + 2 == edges.len() && w[0] <= w[1]));
                    if k + 2 < edges.len() {
                        prop_assert!(w[1] - w[0] >= PieceRule::frames(rule.min_piece));
                    }
                }
            } else {
                prop_assert!(streamed.is_empty());
            }
        }
    }
}
