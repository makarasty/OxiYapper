//! ROVER: the reference text of a recording is what several engines agree on word by word.
//!
//! The word sequences are aligned one after the other into slots (edit distance against the words
//! a slot already holds); each slot then votes. A word with a strict majority of the engines is the
//! reference; a slot without one is unsure (its word is chosen by confidence, else by engine order,
//! so it must not be scored with the rest: no engine may win it by its place in the list). Known
//! limit: an error all engines share is not seen.

use crate::tuning::words;

/// One word an engine gave, with its confidence when the engine reports one.
#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    pub word: String,
    pub p: Option<f32>,
}

/// The normalised words of `text` (case, punctuation and yo as in the recognition test), no
/// confidence.
pub fn heard(text: &str) -> Vec<Heard> {
    words(text)
        .into_iter()
        .map(|word| Heard { word, p: None })
        .collect()
}

/// One word of the consensus: `agree` of `of` engines gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreed {
    pub word: String,
    pub agree: usize,
    pub of: usize,
}

impl Agreed {
    /// More than half of the engines gave this word; a word without that is unsure.
    pub fn majority(&self) -> bool {
        self.agree * 2 > self.of
    }
}

/// What each engine put in a slot, in engine order; `None` is a gap.
type Slot = Vec<Option<Heard>>;

/// Aligns `seq` into `slots` by edit distance: a word matches a slot that holds it, a substitution
/// or a gap costs one.
fn add(slots: &mut Vec<Slot>, seq: &[Heard], engines: usize) {
    let (m, n) = (slots.len(), seq.len());
    let holds = |i: usize, j: usize| slots[i].iter().flatten().any(|h| h.word == seq[j].word);
    let mut dist = vec![(0..=n).collect::<Vec<usize>>()];
    for i in 1..=m {
        let mut row = vec![i; n + 1];
        for j in 1..=n {
            row[j] = (dist[i - 1][j - 1] + usize::from(!holds(i - 1, j - 1)))
                .min(dist[i - 1][j] + 1)
                .min(row[j - 1] + 1);
        }
        dist.push(row);
    }
    let (mut i, mut j) = (m, n);
    let mut out: Vec<Slot> = Vec::with_capacity(m.max(n));
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && dist[i][j] == dist[i - 1][j - 1] + usize::from(!holds(i - 1, j - 1)) {
            let mut slot = slots[i - 1].clone();
            slot.push(Some(seq[j - 1].clone()));
            out.push(slot);
            (i, j) = (i - 1, j - 1);
        } else if i > 0 && dist[i][j] == dist[i - 1][j] + 1 {
            let mut slot = slots[i - 1].clone();
            slot.push(None);
            out.push(slot);
            i -= 1;
        } else {
            let mut slot = vec![None; engines];
            slot.push(Some(seq[j - 1].clone()));
            out.push(slot);
            j -= 1;
        }
    }
    out.reverse();
    *slots = out;
}

/// The votes one word got in a slot.
struct Group<'a> {
    word: &'a str,
    votes: usize,
    /// Sum of the confidences, and how many voters gave one.
    p_sum: f32,
    p_count: usize,
    /// The first engine that gave the word.
    first: usize,
}

impl Group<'_> {
    /// Mean confidence, only when every voter gave one.
    fn mean(&self) -> Option<f32> {
        (self.p_count == self.votes).then(|| self.p_sum / self.votes as f32)
    }
}

/// The word of a slot with most votes, or `None` when gaps outnumber it. A tie goes to the higher
/// mean confidence when both words have one from every voter, else to the earlier engine.
fn vote(slot: &Slot) -> Option<(&str, usize)> {
    let mut groups: Vec<Group> = Vec::new();
    for (engine, h) in slot.iter().enumerate() {
        let Some(h) = h else { continue };
        let at = groups
            .iter()
            .position(|g| g.word == h.word)
            .unwrap_or_else(|| {
                groups.push(Group {
                    word: &h.word,
                    votes: 0,
                    p_sum: 0.0,
                    p_count: 0,
                    first: engine,
                });
                groups.len() - 1
            });
        let g = &mut groups[at];
        g.votes += 1;
        if let Some(p) = h.p {
            g.p_sum += p;
            g.p_count += 1;
        }
    }
    let mut best: Option<&Group> = None;
    for g in &groups {
        let wins = best.is_none_or(|b| {
            g.votes > b.votes
                || (g.votes == b.votes
                    && match (g.mean(), b.mean()) {
                        (Some(x), Some(y)) => x.total_cmp(&y).is_gt(),
                        _ => g.first < b.first,
                    })
        });
        if wins {
            best = Some(g);
        }
    }
    let gaps = slot.iter().filter(|h| h.is_none()).count();
    best.filter(|b| b.votes >= gaps).map(|b| (b.word, b.votes))
}

/// The consensus of the engines' word sequences (their order is the fixed order that settles a tie
/// without confidences). A slot where gaps outnumber the leading word is dropped; on a tie the word
/// stays.
pub fn consensus(seqs: &[Vec<Heard>]) -> Vec<Agreed> {
    let mut slots: Vec<Slot> = Vec::new();
    for (engines, seq) in seqs.iter().enumerate() {
        add(&mut slots, seq, engines);
    }
    slots
        .iter()
        .filter_map(vote)
        .map(|(word, agree)| Agreed {
            word: word.to_owned(),
            agree,
            of: seqs.len(),
        })
        .collect()
}

/// Word errors of a hypothesis against a reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wer {
    /// Words of the reference.
    pub words: usize,
    pub sub: usize,
    pub ins: usize,
    pub del: usize,
    /// Reference words with a Latin letter (the English terms).
    pub latin_words: usize,
    /// Errors on words with a Latin letter: a reference word wrong or missing, or an inserted word.
    pub latin_errors: usize,
}

impl Wer {
    pub fn errors(&self) -> usize {
        self.sub + self.ins + self.del
    }

    /// Errors per reference word; insertions can take it past 1. 1 when only the hypothesis has
    /// words, 0 when there are no errors.
    pub fn rate(&self) -> f64 {
        match (self.errors(), self.words) {
            (0, _) => 0.0,
            (_, 0) => 1.0,
            (e, w) => e as f64 / w as f64,
        }
    }

    fn sub(&mut self) {
        self.sub += 1;
    }

    fn ins(&mut self) {
        self.ins += 1;
    }

    fn del(&mut self) {
        self.del += 1;
    }

    pub fn add(&mut self, other: &Self) {
        self.words += other.words;
        self.sub += other.sub;
        self.ins += other.ins;
        self.del += other.del;
        self.latin_words += other.latin_words;
        self.latin_errors += other.latin_errors;
    }
}

/// The errors counted apart: against the reference words with a strict majority, and against the
/// unsure ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Scored {
    pub main: Wer,
    pub unsure: Wer,
}

fn latin(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_alphabetic())
}

/// Scores `hyp` (normalised words) against the consensus. An insertion counts against the
/// reference word after it (the last one at the end); with an empty reference, in `main`.
pub fn score(reference: &[Agreed], hyp: &[String]) -> Scored {
    let (n, m) = (reference.len(), hyp.len());
    let differs = |i: usize, j: usize| reference[i].word != hyp[j];
    let mut dist = vec![(0..=m).collect::<Vec<usize>>()];
    for i in 1..=n {
        let mut row = vec![i; m + 1];
        for j in 1..=m {
            row[j] = (dist[i - 1][j - 1] + usize::from(differs(i - 1, j - 1)))
                .min(dist[i - 1][j] + 1)
                .min(row[j - 1] + 1);
        }
        dist.push(row);
    }
    let mut out = Scored::default();
    for r in reference {
        let w = if r.majority() {
            &mut out.main
        } else {
            &mut out.unsure
        };
        w.words += 1;
        w.latin_words += usize::from(latin(&r.word));
    }
    // One error counted against reference word `owner`; `kind` bumps its counter.
    let mut count = |owner: Option<usize>, is_latin: bool, kind: fn(&mut Wer)| {
        let unsure = owner.is_some_and(|o| !reference[o].majority());
        let w = if unsure {
            &mut out.unsure
        } else {
            &mut out.main
        };
        kind(w);
        w.latin_errors += usize::from(is_latin);
    };
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && dist[i][j] == dist[i - 1][j - 1] + usize::from(differs(i - 1, j - 1)) {
            if differs(i - 1, j - 1) {
                count(Some(i - 1), latin(&reference[i - 1].word), Wer::sub);
            }
            (i, j) = (i - 1, j - 1);
        } else if i > 0 && dist[i][j] == dist[i - 1][j] + 1 {
            count(Some(i - 1), latin(&reference[i - 1].word), Wer::del);
            i -= 1;
        } else {
            count((n > 0).then(|| i.min(n - 1)), latin(&hyp[j - 1]), Wer::ins);
            j -= 1;
        }
    }
    out
}

/// Word errors of two plain word lists.
pub fn wer(reference: &[String], hyp: &[String]) -> Wer {
    let reference: Vec<Agreed> = reference
        .iter()
        .map(|word| Agreed {
            word: word.clone(),
            agree: 1,
            of: 1,
        })
        .collect();
    score(&reference, hyp).main
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(c: &[Agreed]) -> String {
        c.iter()
            .map(|a| a.word.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn identical_inputs_give_themselves_all_agreed() {
        let c = consensus(&[
            heard("Привет, мир!"),
            heard("привет мир"),
            heard("Привет мир"),
        ]);
        assert_eq!(texts(&c), "привет мир");
        assert!(c.iter().all(|a| a.majority() && a.agree == 3 && a.of == 3));
    }

    #[test]
    fn the_majority_wins_and_the_split_word_is_unsure() {
        let c = consensus(&[
            heard("open the cat now"),
            heard("open the cut now"),
            heard("open the cat now"),
        ]);
        assert_eq!(texts(&c), "open the cat now");
        let agree: Vec<usize> = c.iter().map(|a| a.agree).collect();
        assert_eq!(agree, [3, 3, 2, 3]);
    }

    #[test]
    fn a_word_only_one_engine_inserted_is_dropped_and_a_missed_one_comes_back() {
        let c = consensus(&[heard("a b c"), heard("a x b c"), heard("a b c")]);
        assert_eq!(texts(&c), "a b c");
        let c = consensus(&[heard("a c"), heard("a b c"), heard("a b c")]);
        assert_eq!(texts(&c), "a b c");
        assert_eq!(c[1].agree, 2);
    }

    #[test]
    fn a_tie_goes_to_the_higher_confidence_else_to_the_first_engine() {
        let one = |word: &str, p| {
            vec![Heard {
                word: word.into(),
                p,
            }]
        };
        let c = consensus(&[one("red", Some(0.4)), one("blue", Some(0.9))]);
        assert_eq!(texts(&c), "blue");
        let c = consensus(&[one("red", None), one("blue", Some(0.9))]);
        assert_eq!(texts(&c), "red");
        assert_eq!(c[0].agree, 1);
    }

    #[test]
    fn empty_inputs_give_nothing() {
        assert_eq!(consensus(&[]).len(), 0);
        assert_eq!(consensus(&[vec![], vec![]]).len(), 0);
    }

    #[test]
    fn wer_counts_each_kind_and_the_latin_ones() {
        assert_eq!(wer(&words("a b c"), &words("a b c")).errors(), 0);
        let e = wer(&words("use the docker image"), &words("use a docker"));
        assert_eq!((e.sub, e.ins, e.del, e.words), (1, 0, 1, 4));
        // Every word here is Latin: "the" was replaced and "image" dropped.
        assert_eq!((e.latin_words, e.latin_errors), (4, 2));
        let e = wer(&words("запусти докер"), &words("запусти докер docker"));
        assert_eq!((e.sub, e.ins, e.del, e.latin_errors), (0, 1, 0, 1));
        assert!((wer(&words("a b"), &words("a x")).rate() - 0.5).abs() < f64::EPSILON);
        assert!((wer(&[], &words("a")).rate() - 1.0).abs() < f64::EPSILON);
        assert!(wer(&[], &[]).rate().abs() < f64::EPSILON);
    }

    #[test]
    fn a_slot_without_a_majority_is_scored_apart() {
        // The middle slot is 1/1/1: the engine order picks "b", but no engine may score on it.
        let c = consensus(&[heard("a b c"), heard("a x c"), heard("a y c")]);
        assert_eq!(texts(&c), "a b c");
        let s = score(&c, &words("a z c"));
        assert_eq!((s.main.sub, s.unsure.sub), (0, 1));
        assert_eq!((s.main.words, s.unsure.words), (2, 1));
        let s = score(&c, &words("a b c"));
        assert_eq!((s.main.errors(), s.unsure.errors()), (0, 0));
        let s = score(&c, &words("q b c"));
        assert_eq!((s.main.sub, s.unsure.sub), (1, 0));
        // A 2-1 slot is a majority: the engine in the minority makes an error there.
        let c = consensus(&[heard("a b c"), heard("a x c"), heard("a b c")]);
        assert_eq!(score(&c, &words("a x c")).main.sub, 1);
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn copies_agree_and_wer_of_itself_is_zero(text in "[a-cA-C.,! ]{0,40}", n in 1usize..5) {
                let one = heard(&text);
                let c = consensus(&vec![one.clone(); n]);
                let want: Vec<String> = one.iter().map(|h| h.word.clone()).collect();
                prop_assert_eq!(c.iter().map(|a| a.word.clone()).collect::<Vec<_>>(), want.clone());
                prop_assert!(c.iter().all(|a| a.agree == n && a.majority()));
                prop_assert_eq!(wer(&want, &want).errors(), 0);
            }

            #[test]
            fn errors_are_at_most_the_longer_side(a in "[a-c ]{0,30}", b in "[a-c ]{0,30}") {
                let (x, y) = (words(&a), words(&b));
                prop_assert!(wer(&x, &y).errors() <= x.len().max(y.len()));
            }
        }
    }
}
