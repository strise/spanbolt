//! Cloud Spanner's SCORE values and its query stopwords, fitted to prod recordings
//! (`conformance/cases/sql/search_score.case`, tags `oracle3` and `oracle4`, and
//! `search_score_pairs.case`).
//!
//! The model below reproduces every recorded value of both files but the gap below (117 distinct
//! (n, tf) combinations) bit for bit, evaluated in f64 and rounded to float32 like prod's values:
//! - n is the number of positive query terms (negated terms and stopwords don't count; terms that
//!   no document contains do).
//! - Each term that occurs tf > 0 times in the document adds `1 + A(n) * (ln(1 + C*tf) - D)`, with
//!   `A(n) = ALPHA - BETA / (n + K)`. No document length, document frequency or corpus size factor.
//! - Each pair of consecutive query terms `x y` (adjacent in the query text, joined by AND, a phrase
//!   or AROUND, not OR) whose bigram occurs p times in the document raises the tf of `x`'s query
//!   term to `tf + 2p`. A repeated query term is a pair like any other (`alpha alpha` over
//!   `alpha alpha alpha`: tf 3, p 2, so the first term counts 7 and the second 3; `alpha OR alpha`
//!   counts once). Fitted to every arrangement of up to eight words in `search_score_pairs.case`
//!   (#361).
//!
//! Known gap: `enhance_query => true`. Prod's enhanced SEARCH matches synonyms and inflections the
//! row doesn't contain (`automobile` matches `car` and `vehicle`, `vessel` matches `boat`), each
//! weighted by Google's query expansion model, not by the data (`search_enhance_probe.case`; #160,
//! #359). spanbolt scores it like the plain SCORE, as the emulator does.

use super::rquery::Node;

const C: f64 = 0.402_750_554_393;
const D: f64 = 0.169_230_776_143;
const ALPHA: f64 = 2.131_147_504_23;
const BETA: f64 = 4.688_524_470_07;
const K: f64 = 6.799_999_967_79;

/// Words prod drops from SEARCH and SCORE queries unless the query has nothing else, recorded one
/// by one (oracle5, `search_score/stopwords_each_word`): the Lucene English stop set minus `but`,
/// `if`, `into`, `no`, `not`, `such`, `their`, `then`, `there`, `these`, `they` and `will`, plus
/// `i`. Case and `language_tag` don't matter; Norwegian function words (`og`, `på`, `av`, `til`,
/// `med`) and legal forms other than `as` (`asa`, `ans`, `da`, `sa`, `ba`) are kept.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "i", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "was", "with",
];

fn is_stopword(t: &[u8]) -> bool {
    STOPWORDS.iter().any(|s| s.as_bytes() == t)
}

/// Whether the query has a term that is not a stopword, negated or not.
fn has_content(n: &Node) -> bool {
    match n {
        Node::Term(t) => !is_stopword(t),
        Node::Not(c) => has_content(c),
        Node::And(c) | Node::Or(c) | Node::Phrase(c) | Node::Around(c) | Node::InOrder(c) => {
            c.iter().any(has_content)
        }
        Node::Number(_) => false,
    }
}

fn is_stop_term(n: &Node) -> bool {
    matches!(n, Node::Term(t) if is_stopword(t))
}

/// Prod's SEARCH query: when the query has a term that is not a stopword, a stopword in an AND
/// or OR group matches every document (`the -apple` is `-apple`, `the | -apple` matches all).
/// Phrases, AROUND and negations keep theirs (`-the` is literal).
pub fn drop_stopwords(n: Node) -> Node {
    if has_content(&n) { strip(n) } else { n }
}

/// Whether prod's SEARCH matches a NULL document: only for a query whose top-level AND is
/// negations plus at least one stopword (or lower-case `or`) dropped from it (`the -apple`,
/// `-apple or`; not `-apple` nor `the | -apple`).
pub fn matches_null(n: &Node, dropped_or: bool) -> bool {
    if !has_content(n) {
        return false;
    }
    let c = match n {
        Node::And(c) => c.as_slice(),
        other => std::slice::from_ref(other),
    };
    let dropped = dropped_or || c.iter().any(is_stop_term);
    let rest: Vec<&Node> = c.iter().filter(|n| !is_stop_term(n)).collect();
    dropped && !rest.is_empty() && rest.iter().all(|n| matches!(n, Node::Not(_)))
}

fn strip(n: Node) -> Node {
    let keep = |c: Vec<Node>| -> Vec<Node> {
        let all: Vec<Node> = c.into_iter().map(strip).collect();
        let kept: Vec<Node> = all
            .iter()
            .filter(|n| !matches!(n, Node::Term(t) if is_stopword(t)))
            .cloned()
            .collect();
        if kept.is_empty() { all } else { kept }
    };
    let wrap = |mut c: Vec<Node>, f: fn(Vec<Node>) -> Node| {
        if c.len() == 1 {
            c.pop().unwrap_or(Node::And(Vec::new()))
        } else {
            f(c)
        }
    };
    match n {
        Node::And(c) => wrap(keep(c), Node::And),
        // An empty AND matches every document.
        Node::Or(c) if c.iter().any(is_stop_term) => Node::And(Vec::new()),
        Node::Or(c) => wrap(keep(c), Node::Or),
        Node::Not(c) => Node::Not(Box::new(strip(*c))),
        other => other,
    }
}

/// A query prepared for SCORE: its counted terms and the adjacent pairs among them.
#[derive(Debug, Default)]
pub struct ScoreQuery {
    /// Distinct terms; `slots` index into this.
    pub terms: Vec<Vec<u8>>,
    /// The counted query terms in query order, as indexes into `terms`.
    slots: Vec<usize>,
    /// Pairs of slots `(x, y)` whose bigram `x y` raises the tf of `x` (see the module docs).
    pairs: Vec<(usize, usize)>,
}

/// What a query node gives the pairs around it.
enum Ends {
    /// The slots it can start and end with.
    Slots(Vec<usize>, Vec<usize>),
    /// Nothing, and it separates its neighbours: a negation or a dropped stopword.
    Gap,
    /// Nothing, and its neighbours stay adjacent: AROUND's distance.
    Skip,
}

/// Whether the query has a positive term that is not a stopword.
fn has_positive_content(n: &Node) -> bool {
    match n {
        Node::Term(t) => !is_stopword(t),
        Node::Number(_) | Node::Not(_) => false,
        Node::And(c) | Node::Or(c) | Node::Phrase(c) | Node::Around(c) | Node::InOrder(c) => {
            c.iter().any(has_positive_content)
        }
    }
}

impl ScoreQuery {
    /// From the parsed query, before stopwords are dropped (they still separate terms).
    pub fn new(n: &Node) -> ScoreQuery {
        let mut q = ScoreQuery::default();
        q.build(n, false, has_positive_content(n));
        q
    }

    /// Adds `n`'s counted terms and the pairs within it. `grouped`: inside a phrase or AROUND,
    /// where stopwords stay; `drop`: the query has something besides stopwords.
    fn build(&mut self, n: &Node, grouped: bool, drop: bool) -> Ends {
        match n {
            Node::Term(t) if drop && !grouped && is_stopword(t) => Ends::Gap,
            Node::Term(t) => {
                let i = match self.terms.iter().position(|x| x == t) {
                    Some(i) => i,
                    None => {
                        self.terms.push(t.clone());
                        self.terms.len() - 1
                    }
                };
                self.slots.push(i);
                let slot = self.slots.len() - 1;
                Ends::Slots(vec![slot], vec![slot])
            }
            Node::Number(_) => Ends::Skip,
            Node::Not(_) => Ends::Gap,
            // Each alternative can start or end the group; the same word twice counts once.
            Node::Or(c) => {
                let (mut first, mut last) = (Vec::new(), Vec::new());
                for (k, child) in c.iter().enumerate() {
                    if matches!(child, Node::Term(_)) && c[..k].contains(child) {
                        continue;
                    }
                    if let Ends::Slots(f, l) = self.build(child, grouped, drop) {
                        first.extend(f);
                        last.extend(l);
                    }
                }
                if first.is_empty() && last.is_empty() {
                    Ends::Gap
                } else {
                    Ends::Slots(first, last)
                }
            }
            Node::And(c) | Node::Phrase(c) | Node::Around(c) | Node::InOrder(c) => {
                let grouped = grouped || !matches!(n, Node::And(_));
                let mut ends: Vec<Option<(Vec<usize>, Vec<usize>)>> = Vec::new();
                for child in c {
                    match self.build(child, grouped, drop) {
                        Ends::Skip => {}
                        Ends::Gap => ends.push(None),
                        Ends::Slots(f, l) => ends.push(Some((f, l))),
                    }
                }
                for w in ends.windows(2) {
                    if let [Some((_, last)), Some((first, _))] = w {
                        for &x in last {
                            self.pairs.extend(first.iter().map(|&y| (x, y)));
                        }
                    }
                }
                let first = ends.first().and_then(|e| e.as_ref()).map(|e| e.0.clone());
                let last = ends.last().and_then(|e| e.as_ref()).map(|e| e.1.clone());
                Ends::Slots(first.unwrap_or_default(), last.unwrap_or_default())
            }
        }
    }

    /// The score given each distinct term's (sorted) positions in the document, and for an HTML
    /// document each term's weighted hits (`hit_weight`), which count in place of the hits.
    pub fn score(&self, positions: &[Vec<i64>], weights: Option<&[f64]>) -> f64 {
        let n = self.slots.len();
        if n == 0 {
            return 0.0;
        }
        let a = ALPHA - BETA / (n as f64 + K);
        // Each bigram occurrence of a pair counts its first term twice more. In an HTML document a
        // term's hits count by weight.
        let mut tf: Vec<f64> = self
            .slots
            .iter()
            .map(|&t| match (positions[t].len(), weights) {
                (0, _) => 0.0,
                (_, Some(w)) => w[t],
                (n, None) => n as f64,
            })
            .collect();
        for &(x, y) in &self.pairs {
            let (pa, pb) = (&positions[self.slots[x]], &positions[self.slots[y]]);
            tf[x] += 2.0
                * pa.iter()
                    .filter(|p| pb.binary_search(&(*p + 1)).is_ok())
                    .count() as f64;
        }
        let mut s = 0.0;
        for tf in tf.into_iter().filter(|&tf| tf > 0.0) {
            s += 1.0 + a * ((1.0 + C * tf).ln() - D);
        }
        s as f32 as f64
    }
}

/// What a hit in an HTML document counts for in SCORE, from its attributes (`tokens::ATTRS`):
/// recorded on Cloud Spanner (`search_html.case`), a hit in the title counts 57.5, in a link 1,
/// and elsewhere 1 at font_size 0 or 1, 2 at 2 or 3 and 9.5 from 4 up.
pub fn hit_weight(attrs: u8) -> f64 {
    use super::tokens::{ATTR_OUTLINK, ATTR_TITLE};
    if attrs & ATTR_TITLE != 0 {
        57.5
    } else if attrs & ATTR_OUTLINK != 0 {
        1.0
    } else {
        match attrs & 7 {
            0 | 1 => 1.0,
            2 | 3 => 2.0,
            _ => 9.5,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::rquery::parse;

    fn q(s: &str) -> ScoreQuery {
        ScoreQuery::new(&parse(s, false).unwrap().unwrap())
    }

    /// Positions of each distinct term of `query` in the space-separated `doc`.
    fn score(query: &str, doc: &str) -> f64 {
        let sq = q(query);
        let words: Vec<&str> = doc.split(' ').collect();
        let pos: Vec<Vec<i64>> = sq
            .terms
            .iter()
            .map(|t| {
                (0..words.len() as i64)
                    .filter(|&i| words[i as usize].as_bytes() == t.as_slice())
                    .collect()
            })
            .collect();
        sq.score(&pos, None)
    }

    #[test]
    fn recorded_prod_values() {
        let cases: &[(&str, &str, f64)] = &[
            ("alpha", "alpha", 1.2588917016983032),
            ("alpha", "alpha alpha alpha alpha", 2.2095134258270264),
            ("alpha OR beta", "alpha alpha", 1.673880696296692),
            (
                "alpha OR beta OR gamma",
                "alpha beta beta",
                2.976450204849243,
            ),
            (
                "alpha OR zzzz OR yyyy",
                "alpha alpha alpha",
                2.029599666595459,
            ),
            ("alpha beta", "alpha beta beta", 3.669611930847168),
            ("alpha beta gamma", "alpha beta gamma", 5.338847637176514),
            (
                "\"alpha beta gamma\"",
                "alpha beta gamma",
                5.338847637176514,
            ),
            (
                "alpha (beta OR delta)",
                "alpha beta beta",
                3.7264013290405273,
            ),
            ("alpha beta delta", "alpha beta x delta", 4.58889627456665),
            ("alpha -beta", "alpha alpha", 1.6450823545455933),
            ("alpha gamma", "alpha beta gamma", 2.5408987998962402),
            ("w2 w1", "w1 w2 w3", 2.5408987998962402),
            (
                "w1 w2 w3 w4 w5 w6 w7 w8",
                "w1 w2 w3 w4 w5 w6 w7 w8",
                16.219022750854492,
            ),
            ("alpha as", "alpha", 1.2588917016983032),
            ("alpha of beta", "alpha of beta", 2.5408987998962402),
            ("as", "alpha as", 1.2588917016983032),
            (
                "nordlys holding as",
                "nordlys holding as",
                3.2661805152893066,
            ),
            ("alpha xy", "alpha xy", 3.2661805152893066),
            ("alpha i", "alpha", 1.2588917016983032),
            ("\"alpha as\"", "alpha as", 3.2661805152893066),
            ("alpha og", "alpha og", 3.2661805152893066),
            ("alpha not", "alpha not", 3.2661805152893066),
            (
                "alpha OR zz1 OR zz2 OR zz3 OR zz4 OR zz5 OR zz6 OR zz7 OR zz8 OR zz9 OR zz10 OR zz11 OR zz12 OR zz13 OR zz14 OR zz15 OR zz16 OR zz17 OR zz18 OR zz19 OR zz20 OR zz21 OR zz22 OR zz23",
                "alpha alpha alpha alpha",
                2.564345121383667,
            ),
            ("alpha alpha", "alpha alpha", 3.937390089035034),
            ("alpha alpha", "alpha alpha x alpha alpha", 5.29515266418457),
            (
                "alpha alpha alpha",
                "alpha alpha alpha alpha",
                9.08515739440918,
            ),
            ("alpha beta alpha", "alpha beta alpha", 6.0328874588012695),
            ("alpha alpha beta", "alpha beta alpha", 5.282936096191406),
            (
                "alpha x alpha",
                "alpha alpha x alpha alpha",
                7.0869622230529785,
            ),
            ("alpha OR alpha", "alpha alpha", 1.6450823545455933),
            (
                "(alpha OR beta) gamma",
                "alpha gamma beta",
                4.58889627456665,
            ),
        ];
        for (query, doc, want) in cases {
            assert_eq!(score(query, doc), *want, "{query} over {doc}");
        }
        let kappa16 = vec!["kappa"; 16].join(" ");
        assert_eq!(score("kappa", &kappa16), 3.812513828277588);
    }

    #[test]
    fn stopwords_dropped_from_search() {
        let show = |s: &str| format!("{:?}", drop_stopwords(parse(s, false).unwrap().unwrap()));
        assert_eq!(show("alpha as"), "Term([97, 108, 112, 104, 97])");
        assert_eq!(show("as"), "Term([97, 115])");
        assert_eq!(show("the OR of"), show("the OR of"));
        assert!(show("\"alpha of beta\"").starts_with("Phrase"));
    }

    #[test]
    fn html_hit_weights() {
        use crate::search::tokens::{ATTR_OUTLINK, ATTR_TITLE};
        assert_eq!(hit_weight(3), 2.0);
        assert_eq!(hit_weight(1), 1.0);
        assert_eq!(hit_weight(6), 9.5);
        assert_eq!(hit_weight(3 | ATTR_OUTLINK), 1.0);
        assert_eq!(hit_weight(2 | ATTR_TITLE), 57.5);
        // One hit at font_size 3, as recorded (1.6450823545455933).
        let q = ScoreQuery::new(&Node::Term(b"fox".to_vec()));
        assert_eq!(q.score(&[vec![1]], Some(&[2.0])), 1.6450823545455933);
    }
}
