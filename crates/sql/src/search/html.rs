//! Cloud Spanner's `TOKENIZE_FULLTEXT(..., content_type => 'text/html')`, fitted to production
//! recordings (`conformance/cases/sql/search_html*.case`; the probes are in #378). The emulator
//! has no HTML mode: it tokenizes the markup as plain text.
//!
//! The document is read by a lenient tag scanner, not an HTML5 tree builder (production keeps
//! text a tree builder would move or drop, such as a `<td>` outside a table):
//! - Comments, `<!doctype>`, and `script` and `style` with their content are dropped; `<?...>`
//!   and other `<!...>` declarations are a gap. Entities are decoded as HTML5 decodes them in
//!   text (`&amp`, `&eacute` and the other legacy names need no `;`), except `&#0;`, which stays.
//! - Inline formatting tags (`b`, `i`, `u`, `em`, `strong`, `font`, `small`, `big`, `tt`, `s`,
//!   `strike`, `nobr`, `blink`, `wbr`, `a` without `href`) don't split words: `a<b>b</b>c` is
//!   one token. Phrase tags (`span`, `code`, `sup`, `abbr`, `cite`, ...), `a href`, `head`,
//!   `body` and table parts outside a table split words without a gap.
//! - Every other element, known or not, puts a gap between the positions around it. Between two
//!   texts each start tag adds 1, each end tag of an open element adds 1 (an unmatched `</p>` or
//!   `</br>` too), and an end tag followed by a start tag of the same name counts once
//!   (`</p><p>` is 1, `<p></p>` is 2). The end tags of `li`, `td`, `tr`, `th`, `dt`, `dd` and
//!   `option` add nothing when another tag follows them (`</li></ul>` is 1).
//! - Text in the document's first `<title>` carries `title` (later titles are dropped), text in
//!   `<a href>` carries `outlink`, and `<img alt>` text is indexed.
//! - Words are tokenized as plain text is (`tokens::fulltext_tokens`), within runs of the same
//!   style: single letters don't join across a style change (`<b>a</b> b c` is `a, bc`).
//! - `font_size` is relative to the whole document, weighted by letters (`font_sizes`).

use super::tokens::fulltext_tokens;

/// A token of an HTML document.
#[derive(Debug, Clone, PartialEq)]
pub struct HtmlToken {
    pub text: String,
    /// At the position of the token before it (`tokens::ALT`).
    pub alt: bool,
    /// Positions skipped before this token.
    pub gap: u32,
    pub font_size: u8,
    pub title: bool,
    pub outlink: bool,
}

/// What production's relative font size is computed from.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Style {
    /// HTML font size, 1 to 7 (3 is the default).
    level: i8,
    bold: bool,
    italic: bool,
    mono: bool,
    /// `sup` or `sub`.
    script: bool,
    /// `h1` to `h6`, 0 outside headings.
    heading: u8,
    link: bool,
    title: bool,
}

impl Style {
    fn plain() -> Style {
        Style {
            level: 3,
            ..Style::default()
        }
    }
}

/// How an element breaks the text around it.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// Doesn't split words.
    Inline,
    /// Splits words, no gap.
    Split,
    /// A gap between positions.
    Gap,
}

fn kind(name: &str, in_table: bool, in_select: bool, has_href: bool) -> Kind {
    match name {
        "b" | "strong" | "i" | "em" | "u" | "font" | "small" | "big" | "tt" | "s" | "strike"
        | "nobr" | "blink" | "wbr" | "basefont" => Kind::Inline,
        "a" if has_href => Kind::Split,
        "a" => Kind::Inline,
        "span" | "abbr" | "q" | "dfn" | "acronym" | "sup" | "sub" | "code" | "kbd" | "samp"
        | "var" | "del" | "ins" | "cite" | "head" | "body" | "html" | "frame" | "frameset"
        | "meta" => Kind::Split,
        "caption" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th" | "col" | "colgroup"
            if !in_table =>
        {
            Kind::Split
        }
        "col" | "colgroup" => Kind::Split,
        "option" if !in_select => Kind::Split,
        _ => Kind::Gap,
    }
}

fn is_void(name: &str) -> bool {
    matches!(
        name,
        "br" | "hr"
            | "img"
            | "input"
            | "area"
            | "embed"
            | "param"
            | "link"
            | "base"
            | "meta"
            | "col"
            | "wbr"
            | "frame"
            | "source"
            | "track"
            | "keygen"
            | "basefont"
            | "isindex"
    )
}

/// Elements whose end tag adds no gap when another tag follows it.
fn optional_end(name: &str) -> bool {
    matches!(name, "li" | "td" | "tr" | "th" | "dt" | "dd" | "option")
}

/// Elements an open tag of `name` closes first (`<p><p>`, `<li><li>`).
fn closes(name: &str, open: &str) -> bool {
    match name {
        "p" => open == "p",
        "li" => open == "li",
        "dt" | "dd" => matches!(open, "dt" | "dd"),
        "tr" => matches!(open, "tr" | "td" | "th"),
        "td" | "th" => matches!(open, "td" | "th"),
        "option" => open == "option",
        _ => false,
    }
}

/// The style inside a start tag.
fn styled(mut s: Style, name: &str, attrs: &[(String, String)]) -> Style {
    let attr = |n: &str| attrs.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
    match name {
        "b" | "strong" => s.bold = true,
        "i" | "var" | "cite" | "address" | "del" | "ins" => s.italic = true,
        "th" => s.bold = true,
        "tt" | "code" | "kbd" | "samp" | "pre" => s.mono = true,
        "sup" | "sub" => s.script = true,
        "big" => s.level = (s.level + 1).min(7),
        "small" => s.level = (s.level - 1).max(1),
        "a" if attr("href").is_some() => s.link = true,
        "font" => {
            if let Some(v) = attr("size").map(str::trim) {
                let n = v.trim_start_matches(['+', '-']).parse::<i8>().ok();
                if let Some(n) = n {
                    s.level = match v.as_bytes()[0] {
                        b'+' => 3 + n,
                        b'-' => 3 - n,
                        _ => n,
                    }
                    .clamp(1, 7);
                }
            }
        }
        _ => {}
    }
    if let Some(h) = name
        .strip_prefix('h')
        .and_then(|d| d.parse::<u8>().ok())
        .filter(|d| (1..=6).contains(d))
    {
        s.heading = h;
        s.bold = true;
    }
    if let Some(css) = attr("style")
        && let Some(level) = css_font_level(css, s.level)
    {
        s.level = level;
    }
    s
}

/// HTML font sizes 1 to 7 in CSS pixels.
const LEVEL_PX: [f64; 7] = [10.0, 13.0, 16.0, 18.0, 24.0, 32.0, 48.0];

/// The HTML font size nearest a CSS `font-size` declaration.
fn css_font_level(css: &str, current: i8) -> Option<i8> {
    let lower = css.to_ascii_lowercase();
    let at = lower.find("font-size")?;
    let v = lower[at + "font-size".len()..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let v = v.split(';').next()?.trim();
    let current_px = LEVEL_PX[(current.clamp(1, 7) - 1) as usize];
    let px = match v {
        "xx-small" | "x-small" => 10.0,
        "small" => 13.0,
        "medium" => 16.0,
        "large" => 18.0,
        "x-large" => 24.0,
        "xx-large" => 32.0,
        "xxx-large" => 48.0,
        "larger" => current_px * 1.2,
        "smaller" => current_px / 1.2,
        _ => {
            let n = v.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
            let num: f64 = v[..n].parse().ok()?;
            match v[n..].trim() {
                "px" => num,
                "pt" => num * 4.0 / 3.0,
                "em" | "rem" => num * current_px,
                "%" => num * current_px / 100.0,
                _ => return None,
            }
        }
    };
    let (i, _) = LEVEL_PX
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - px).abs().total_cmp(&(b.1 - px).abs()))?;
    Some(i as i8 + 1)
}

/// A piece of the document's text, or a break between pieces.
#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Text(String, Style),
    /// Splits words; the number of positions to skip, 0 for none.
    Break(u32),
}

/// A tag between two texts, for the gap count.
struct Edge {
    open: bool,
    name: String,
    counts: bool,
}

/// The gap the tags between two texts make (see the module comment).
fn gap_of(edges: &[Edge]) -> u32 {
    let n = edges.len();
    let mut total = 0u32;
    let mut closed: Vec<&str> = Vec::new();
    for (i, e) in edges.iter().enumerate() {
        if !e.counts {
            continue;
        }
        if e.open {
            if let Some(k) = closed.iter().position(|c| *c == e.name) {
                closed.remove(k);
                continue;
            }
            total += 1;
        } else {
            if optional_end(&e.name) && i + 1 < n {
                continue;
            }
            total += 1;
            closed.push(&e.name);
        }
    }
    total
}

struct Parser {
    pieces: Vec<Piece>,
    stack: Vec<(String, Style)>,
    edges: Vec<Edge>,
    split: bool,
    in_head: bool,
    title_seen: bool,
    body_text: bool,
}

impl Parser {
    fn style(&self) -> Style {
        self.stack.last().map_or_else(Style::plain, |(_, s)| *s)
    }

    fn in_table(&self) -> bool {
        self.stack.iter().any(|(n, _)| n == "table")
    }

    fn in_select(&self) -> bool {
        self.stack.iter().any(|(n, _)| n == "select")
    }

    fn edge(&mut self, open: bool, name: &str, counts: bool) {
        self.split = true;
        self.edges.push(Edge {
            open,
            name: name.to_string(),
            counts,
        });
    }

    /// Text. Whitespace ends the run of tags before it without adding a token.
    fn text(&mut self, t: String, style: Style) {
        let blank = t.chars().all(char::is_whitespace);
        if !self.edges.is_empty() || self.split {
            let gap = gap_of(&self.edges);
            self.pieces.push(Piece::Break(gap));
            self.edges.clear();
            self.split = false;
        }
        if blank {
            if !t.is_empty() {
                self.pieces.push(Piece::Text(t, style));
            }
            return;
        }
        if !style.title {
            self.body_text = true;
            self.in_head = false;
        }
        self.pieces.push(Piece::Text(t, style));
    }

    fn start(&mut self, name: &str, attrs: &[(String, String)]) {
        let href = attrs.iter().any(|(k, _)| k == "href");
        let k = kind(name, self.in_table(), self.in_select(), href);
        // Implied end tags (`<p><p>`, `<li><li>`) add nothing.
        if let Some(i) = self.stack.iter().rposition(|(n, _)| closes(name, n)) {
            let stop = self.stack[i + 1..]
                .iter()
                .any(|(n, _)| matches!(n.as_str(), "table" | "ul" | "ol" | "dl" | "select"));
            if !stop {
                self.stack.truncate(i);
            }
        }
        match name {
            "head" if !self.body_text => self.in_head = true,
            "body" => {
                if self.in_head {
                    self.in_head = false;
                    self.edge(false, "head", true);
                }
            }
            _ => {}
        }
        match k {
            Kind::Inline => {}
            Kind::Split => self.split = true,
            Kind::Gap => self.edge(true, name, true),
        }
        let style = styled(self.style(), name, attrs);
        if name == "img"
            && let Some((_, alt)) = attrs.iter().find(|(k, _)| k == "alt")
        {
            self.text(alt.clone(), style);
            self.split = true;
        }
        if !is_void(name) {
            self.stack.push((name.to_string(), style));
        }
    }

    fn end(&mut self, name: &str) {
        let href = name != "a"
            || self
                .stack
                .iter()
                .rfind(|(n, _)| n == "a")
                .is_some_and(|(_, s)| s.link);
        let k = kind(name, self.in_table(), self.in_select(), href);
        if name == "head" && self.in_head {
            self.in_head = false;
            self.edge(false, "head", true);
            return;
        }
        let Some(i) = self.stack.iter().rposition(|(n, _)| n == name) else {
            match (name, k) {
                ("p" | "br", _) => self.edge(true, name, true),
                (_, Kind::Inline) => {}
                _ => self.split = true,
            }
            return;
        };
        self.stack.truncate(i);
        match k {
            Kind::Inline => {}
            Kind::Split => self.split = true,
            Kind::Gap => self.edge(false, name, true),
        }
    }

    /// The first `<title>`: its text carries `title`; later ones are dropped.
    fn title(&mut self, text: &str) {
        if self.title_seen {
            return;
        }
        self.title_seen = true;
        if !self.body_text {
            self.in_head = true;
        }
        self.edge(true, "title", true);
        let mut s = self.style();
        s.title = true;
        self.text(decode_entities(text), s);
        self.edge(false, "title", true);
    }
}

/// The document as text pieces and breaks.
fn parse(html: &str) -> Vec<Piece> {
    let mut p = Parser {
        pieces: Vec::new(),
        stack: Vec::new(),
        edges: Vec::new(),
        split: false,
        in_head: false,
        title_seen: false,
        body_text: false,
    };
    let b = html.as_bytes();
    let mut i = 0;
    let mut text = String::new();
    let flush = |p: &mut Parser, text: &mut String| {
        if !text.is_empty() {
            let t = decode_entities(text);
            let s = p.style();
            p.text(t, s);
            text.clear();
        }
    };
    while i < b.len() {
        let Some(off) = html[i..].find('<') else {
            text.push_str(&html[i..]);
            break;
        };
        text.push_str(&html[i..i + off]);
        i += off;
        let rest = &html[i..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            flush(&mut p, &mut text);
            p.split = true;
            i = match comment.find("-->") {
                Some(e) => i + 4 + e + 3,
                None => b.len(),
            };
            continue;
        }
        let next = rest.as_bytes().get(1).copied();
        if matches!(next, Some(b'!' | b'?')) {
            flush(&mut p, &mut text);
            let doctype = rest.len() >= 9 && rest[2..9].eq_ignore_ascii_case("doctype");
            if doctype {
                p.split = true;
            } else {
                p.edge(true, "?", true);
            }
            i = match rest.find('>') {
                Some(e) => i + e + 1,
                None => b.len(),
            };
            continue;
        }
        let end = next == Some(b'/');
        let name_at = if end { 2 } else { 1 };
        if !rest
            .as_bytes()
            .get(name_at)
            .is_some_and(u8::is_ascii_alphabetic)
        {
            text.push('<');
            i += 1;
            continue;
        }
        let Some((tag, len)) = scan_tag(&rest[name_at..]) else {
            // No `>`: a bare name stays text (`a<b`), anything longer is dropped.
            if rest[1..].contains(|c: char| c.is_ascii_whitespace()) {
                i = b.len();
            } else {
                text.push_str(rest);
                i = b.len();
            }
            continue;
        };
        flush(&mut p, &mut text);
        i += name_at + len;
        if end {
            p.end(&tag.name);
            continue;
        }
        match tag.name.as_str() {
            "script" | "style" => {
                i = raw_end(html, i, &tag.name).1;
            }
            "title" | "textarea" | "xmp" => {
                let (body_end, after) = raw_end(html, i, &tag.name);
                let body = &html[i..body_end];
                i = after;
                if tag.name == "title" {
                    p.title(body);
                    continue;
                }
                p.start(&tag.name, &tag.attrs);
                let t = if tag.name == "xmp" {
                    body.to_string()
                } else {
                    decode_entities(body)
                };
                let s = p.style();
                p.text(t, s);
                p.end(&tag.name);
            }
            "plaintext" => {
                p.start(&tag.name, &tag.attrs);
                let s = p.style();
                p.text(html[i..].to_string(), s);
                i = b.len();
            }
            name => p.start(name, &tag.attrs),
        }
    }
    flush(&mut p, &mut text);
    p.pieces
}

/// Where the raw text of `name` that starts at `i` ends, and where scanning goes on after its
/// end tag (the end of the document when it has none).
fn raw_end(html: &str, i: usize, name: &str) -> (usize, usize) {
    let lower = html[i..].to_ascii_lowercase();
    let close = format!("</{name}");
    match lower.find(&close) {
        Some(e) => {
            let after = i + e + close.len();
            let gt = html[after..]
                .find('>')
                .map_or(html.len(), |g| after + g + 1);
            (i + e, gt)
        }
        None => (html.len(), html.len()),
    }
}

struct Tag {
    name: String,
    attrs: Vec<(String, String)>,
}

/// A tag's name and attributes, from just after `<` or `</`; None when it has no `>`.
fn scan_tag(s: &str) -> Option<(Tag, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'/' && b[i] != b'>' {
        i += 1;
    }
    let name = s[..i].to_ascii_lowercase();
    let mut attrs = Vec::new();
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        match b.get(i) {
            None => return None,
            Some(b'>') => return Some((Tag { name, attrs }, i + 1)),
            _ => {}
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'/' | b'>' | b'=') {
            i += 1;
        }
        let key = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if b.get(i) == Some(&b'=') {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            match b.get(i) {
                Some(&q @ (b'"' | b'\'')) => {
                    let e = s[i + 1..].find(q as char)?;
                    value = decode_entities(&s[i + 1..i + 1 + e]);
                    i += e + 2;
                }
                _ => {
                    let st = i;
                    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                        i += 1;
                    }
                    value = decode_entities(&s[st..i]);
                }
            }
        }
        if i == start {
            i += 1;
        }
        attrs.push((key, value));
    }
}

/// Splits words without joining the single letters around it (`tokens::joined_letters`).
const SPLIT: char = '\t';

/// Decodes character references as HTML5 does in text, except that `&#0;` reads as `&` and `0`
/// and a reference out of Unicode's range splits words.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match entity(rest) {
            Some((c, n)) => {
                out.push_str(&c);
                rest = &rest[n..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character `s` (starting at `&`) refers to, and its length.
fn entity(s: &str) -> Option<(String, usize)> {
    let b = s.as_bytes();
    if b.get(1) == Some(&b'#') {
        let hex = matches!(b.get(2), Some(b'x' | b'X'));
        let start = if hex { 3 } else { 2 };
        let digits = s[start..]
            .bytes()
            .take_while(|c| {
                if hex {
                    c.is_ascii_hexdigit()
                } else {
                    c.is_ascii_digit()
                }
            })
            .count();
        if digits == 0 {
            return None;
        }
        let mut n = start + digits;
        let v = u32::from_str_radix(&s[start..n], if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
        if b.get(n) == Some(&b';') {
            n += 1;
        }
        // `&#0;` reads as `&` and `0`; production splits words at a character out of range.
        return Some(match char::from_u32(v) {
            _ if v == 0 => ("&\t0".to_string(), n),
            Some(c) => (c.to_string(), n),
            None => (SPLIT.to_string(), n),
        });
    }
    let len = s[1..].bytes().take_while(u8::is_ascii_alphanumeric).count();
    let name = &s[1..1 + len];
    if s.as_bytes().get(1 + len) == Some(&b';')
        && let Ok(k) = ENTITIES.binary_search_by(|(n, _, _)| n.cmp(&name))
    {
        return Some((ENTITIES[k].1.to_string(), len + 2));
    }
    // A legacy name without `;`: the longest one that is a prefix (`&notin` is `¬in`).
    (1..=len).rev().find_map(|l| {
        let k = ENTITIES
            .binary_search_by(|(n, _, _)| n.cmp(&&name[..l]))
            .ok()?;
        ENTITIES[k].2.then(|| (ENTITIES[k].1.to_string(), l + 1))
    })
}

/// Punctuation SNIPPET puts after an element's text when the element ends, strongest first.
fn snippet_punct(name: &str) -> Option<char> {
    match name {
        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" | "ol" | "ul" => {
            Some('.')
        }
        "li" => Some(';'),
        "td" | "th" => Some(','),
        _ => None,
    }
}

fn punct_rank(c: char) -> u8 {
    match c {
        '.' => 4,
        ':' => 3,
        ';' => 2,
        _ => 1,
    }
}

/// Tags SNIPPET joins the text around without a space (`fox<span>brown</span>` is `foxbrown`).
fn snippet_joins(name: &str) -> bool {
    matches!(
        name,
        "span"
            | "abbr"
            | "q"
            | "dfn"
            | "acronym"
            | "sup"
            | "sub"
            | "code"
            | "kbd"
            | "samp"
            | "var"
            | "del"
            | "ins"
            | "cite"
            | "a"
    ) || kind(name, false, false, false) == Kind::Inline
}

/// The text SNIPPET cuts from an HTML document, and each character's index in the document.
/// Production leaves out the title, scripts, styles, comments and `img alt`, decodes entities,
/// and ends paragraphs, headings and lists with `.` (list items with `;`, table cells with `,`, a
/// list after text starts with `:`). That punctuation sits at the element's start tag: a snippet
/// that ends with an element's text ends there in the source (`fox<p>brown</p>` ends at 4).
pub fn snippet_source(html: &str) -> (String, Vec<usize>, Vec<usize>) {
    let mut out = String::with_capacity(html.len());
    // Tags the text joins across that still end a word (`fox<span>brown</span>`), and whether
    // each open `a` has an href.
    let mut splits: Vec<usize> = Vec::new();
    let mut a_href: Vec<bool> = Vec::new();
    let mut src: Vec<usize> = Vec::with_capacity(html.len());
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut punct: Option<(char, usize)> = None;
    let mut space: Option<usize> = None;
    // The strongest punctuation, at the first element's start tag (`</li></ul>` is `.` at `<li>`).
    fn add(p: &mut Option<(char, usize)>, c: char, at: usize) {
        match p {
            Some((q, _)) if punct_rank(c) > punct_rank(*q) => *q = c,
            Some(_) => {}
            None => *p = Some((c, at)),
        }
    }
    fn flush(
        out: &mut String,
        src: &mut Vec<usize>,
        punct: &mut Option<(char, usize)>,
        space: &mut Option<usize>,
        last: bool,
    ) {
        let ends_word = out
            .trim_end()
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if let Some((c, at)) = punct.take()
            && ends_word
        {
            out.push(c);
            src.push(at);
            *space = space.or(Some(at));
        }
        if let Some(at) = space.take()
            && !out.is_empty()
            && !last
        {
            out.push(' ');
            src.push(at);
        }
    }
    let text = |out: &mut String,
                src: &mut Vec<usize>,
                punct: &mut Option<(char, usize)>,
                space: &mut Option<usize>,
                t: &str,
                at: usize,
                decode: bool| {
        if t.is_empty() {
            return;
        }
        flush(out, src, punct, space, false);
        let mut i = 0;
        while i < t.len() {
            if decode
                && t.as_bytes()[i] == b'&'
                && let Some((d, n)) = entity(&t[i..])
            {
                for c in d.chars() {
                    out.push(if c == SPLIT { ' ' } else { c });
                    src.push(at + i);
                }
                i += n;
                continue;
            }
            let c = t[i..].chars().next().expect("a char");
            out.push(c);
            src.push(at + i);
            i += c.len_utf8();
        }
    };
    let b = html.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let Some(off) = html[i..].find('<') else {
            text(
                &mut out,
                &mut src,
                &mut punct,
                &mut space,
                &html[i..],
                i,
                true,
            );
            break;
        };
        text(
            &mut out,
            &mut src,
            &mut punct,
            &mut space,
            &html[i..i + off],
            i,
            true,
        );
        i += off;
        let at = i;
        let rest = &html[i..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            i = comment.find("-->").map_or(b.len(), |e| i + 4 + e + 3);
            continue;
        }
        let next = rest.as_bytes().get(1).copied();
        if matches!(next, Some(b'!' | b'?')) {
            i = rest.find('>').map_or(b.len(), |e| i + e + 1);
            continue;
        }
        let end = next == Some(b'/');
        let name_at = if end { 2 } else { 1 };
        if !rest
            .as_bytes()
            .get(name_at)
            .is_some_and(u8::is_ascii_alphabetic)
        {
            text(&mut out, &mut src, &mut punct, &mut space, "<", i, false);
            i += 1;
            continue;
        }
        let Some((tag, len)) = scan_tag(&rest[name_at..]) else {
            if !rest[1..].contains(|c: char| c.is_ascii_whitespace()) {
                text(&mut out, &mut src, &mut punct, &mut space, rest, i, false);
            }
            break;
        };
        i += name_at + len;
        let name = tag.name.as_str();
        let has_href = match (name, end) {
            ("a", true) => a_href.pop().unwrap_or(false),
            ("a", false) => {
                let h = tag.attrs.iter().any(|(k, _)| k == "href");
                a_href.push(h);
                h
            }
            _ => false,
        };
        if !snippet_joins(name) {
            space = space.or(Some(at));
        } else if kind(name, false, false, has_href) != Kind::Inline {
            splits.push(at);
        }
        if end {
            if let Some(k) = stack.iter().rposition(|(n, _)| n == name) {
                for (n, open) in stack.drain(k..).rev() {
                    if let Some(c) = snippet_punct(&n) {
                        add(&mut punct, c, open);
                    }
                }
            }
            continue;
        }
        match name {
            "script" | "style" => {
                i = raw_end(html, i, name).1;
                continue;
            }
            // Production leaves every title out of snippets.
            "title" => {
                i = raw_end(html, i, name).1;
                continue;
            }
            "textarea" | "xmp" => {
                let (body_end, after) = raw_end(html, i, name);
                text(
                    &mut out,
                    &mut src,
                    &mut punct,
                    &mut space,
                    &html[i..body_end],
                    i,
                    name == "textarea",
                );
                i = after;
                space = space.or(Some(at));
                continue;
            }
            "plaintext" => {
                text(
                    &mut out,
                    &mut src,
                    &mut punct,
                    &mut space,
                    &html[i..],
                    i,
                    false,
                );
                break;
            }
            _ => {}
        }
        if let Some(k) = stack.iter().rposition(|(n, _)| closes(name, n)) {
            for (n, open) in stack.drain(k..).rev() {
                if let Some(c) = snippet_punct(&n) {
                    add(&mut punct, c, open);
                }
            }
        }
        if matches!(name, "ol" | "ul") && !out.trim_end().is_empty() {
            add(&mut punct, ':', at);
        }
        let cell = matches!(name, "td" | "th");
        if !is_void(name) && (!cell || stack.iter().any(|(n, _)| n == "table")) {
            stack.push((name.to_string(), at));
        }
    }
    for (n, open) in stack.drain(..).rev() {
        if snippet_punct(&n).is_some() {
            add(&mut punct, '.', open);
        }
    }
    // A snippet drops the punctuation that ends the text.
    if let Some((c, _)) = &mut punct {
        *c = '.';
    }
    space = None;
    flush(&mut out, &mut src, &mut punct, &mut space, true);
    // Byte offsets to character indices.
    let mut char_at = vec![0usize; html.len() + 1];
    for (k, (bi, _)) in html.char_indices().enumerate() {
        char_at[bi] = k;
    }
    (
        out,
        src.into_iter().map(|b| char_at[b]).collect(),
        splits.into_iter().map(|b| char_at[b]).collect(),
    )
}

/// A run of text in one style, the unit tokens are read from.
struct Run {
    text: String,
    style: Style,
}

/// Cloud Spanner's tokens of an HTML document.
pub fn tokenize(html: &str) -> Vec<HtmlToken> {
    tokenize_with(html, &MODEL)
}

fn tokenize_with(html: &str, model: &FontModel) -> Vec<HtmlToken> {
    let pieces = parse(html);
    // Words keep the style of their first character; runs of words in one style are tokenized
    // together.
    let mut segments: Vec<(u32, Vec<Run>)> = vec![(0, Vec::new())];
    let mut word_style: Option<Style> = None;
    for piece in pieces {
        match piece {
            Piece::Break(g) => {
                let (gap, runs) = segments.last_mut().expect("a segment");
                if runs.is_empty() {
                    *gap += g;
                } else {
                    segments.push((g, Vec::new()));
                }
                word_style = None;
            }
            Piece::Text(t, style) => {
                let runs = &mut segments.last_mut().expect("a segment").1;
                for c in t.chars() {
                    let space = c.is_ascii_whitespace();
                    if space {
                        word_style = None;
                    }
                    let s = match (space, word_style) {
                        (false, Some(w)) => w,
                        (false, None) => {
                            word_style = Some(style);
                            style
                        }
                        (true, _) => runs.last().map_or(style, |r| r.style),
                    };
                    match runs.last_mut() {
                        Some(r) if r.style == s => r.text.push(c),
                        _ => runs.push(Run {
                            text: c.to_string(),
                            style: s,
                        }),
                    }
                }
            }
        }
    }
    let mut letters: Vec<(Style, usize)> = Vec::new();
    for (_, runs) in &segments {
        for r in runs {
            let n = r.text.chars().filter(|c| c.is_alphanumeric()).count();
            match letters.iter_mut().find(|(s, _)| *s == r.style) {
                Some((_, m)) => *m += n,
                None => letters.push((r.style, n)),
            }
        }
    }
    let sizes = font_sizes(&letters, model);
    let mut out: Vec<HtmlToken> = Vec::new();
    for (gap, runs) in segments {
        let mut gap = gap;
        for r in runs {
            let size = sizes
                .iter()
                .find(|(s, _)| *s == r.style)
                .map_or(3, |(_, f)| *f);
            // `<` and `>` in text (`a < b`, `&lt;/b&gt;`) split words and are no tokens.
            let text = r.text.replace(['<', '>'], &SPLIT.to_string());
            for (text, alt) in fulltext_tokens(&text) {
                out.push(HtmlToken {
                    text,
                    alt,
                    gap: if out.is_empty() { 0 } else { gap },
                    font_size: size,
                    title: r.style.title,
                    outlink: r.style.link,
                });
                gap = 0;
            }
        }
    }
    out
}

/// The fitted constants of production's relative font size (`font_sizes`, dec_c5b8a661).
#[derive(Debug, Clone, Copy)]
struct FontModel {
    /// Each HTML font size's value, 1 to 7.
    level: [f64; 7],
    /// The least value of text in `h1` to `h6`.
    heading: [f64; 6],
    bold: f64,
    italic: f64,
    link: f64,
    /// Taken off monospace and `sup`/`sub` text.
    small: f64,
    /// The ratio of a style's value to the document's mean at which `font_size` reaches 1 to 6.
    ratio: [f64; 6],
}

const MODEL: FontModel = FontModel {
    level: [1.1952, 2.2352, 3.2, 4.2, 5.2, 6.2, 7.0848],
    heading: [5.568, 4.5, 4.4, 3.44, 3.3871, 3.4],
    bold: 1.004,
    italic: 0.6,
    link: 0.6,
    small: 0.6,
    ratio: [0.3626, 0.6746, 0.9705, 1.2744, 1.5847, 1.8749],
};

/// A style's size on the scale `font_sizes` averages.
fn size_value(s: &Style, m: &FontModel) -> f64 {
    let mut v = m.level[(s.level.clamp(1, 7) - 1) as usize];
    if s.heading > 0 {
        v = v.max(m.heading[(s.heading - 1) as usize]);
    }
    if s.bold {
        v += m.bold;
    }
    if s.italic {
        v += m.italic;
    }
    if s.link {
        v += m.link;
    }
    if s.mono || s.script {
        v -= m.small;
    }
    v.max(0.1)
}

/// Each style's `font_size`: production's sizes are relative to the letter-weighted mean of the
/// document's sizes, by thresholds on a style's ratio to it. Production's exact rule isn't known:
/// no single mean fits every probe, so `MODEL` is fitted to 1,648 Cloud Spanner documents (the
/// recorded `sql/search_html` cases weighted to pass) and stays an accepted difference
/// (dec_c5b8a661, #383): it misses some sizes of `sql/search_html_font_grid`.
fn font_sizes(letters: &[(Style, usize)], m: &FontModel) -> Vec<(Style, u8)> {
    let total: usize = letters.iter().map(|(_, n)| n).sum();
    let mean = (total > 0).then(|| {
        letters
            .iter()
            .map(|(s, n)| size_value(s, m) * *n as f64)
            .sum::<f64>()
            / total as f64
    });
    letters
        .iter()
        .map(|(s, _)| {
            let r = mean.map_or(1.0, |mean| size_value(s, m) / mean);
            (*s, m.ratio.iter().filter(|&&t| r >= t).count() as u8)
        })
        .collect()
}

include!("html_entities.rs");

#[cfg(test)]
mod tests {
    use super::*;

    fn show(html: &str) -> String {
        tokenize(html)
            .iter()
            .map(|t| {
                let mut s = String::new();
                if t.gap > 0 {
                    s.push_str(&format!("<{}>", t.gap));
                }
                s.push_str(&t.text);
                if t.title {
                    s.push_str("(title)");
                }
                if t.outlink {
                    s.push_str("(outlink)");
                }
                s
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn tags_and_gaps() {
        assert_eq!(
            show("a<script>var x=1;</script>b<style>p{}</style>c<!-- d -->e"),
            "abc e"
        );
        assert_eq!(
            show("<title>a</title><p>b</p><div>c</div>d<br>e"),
            "a(title) <2>b <2>c <1>d <1>e"
        );
        assert_eq!(show("aa<p></p>bb"), "aa <2>bb");
        assert_eq!(show("aa<p><p><p>bb"), "aa <3>bb");
        assert_eq!(show("<p>one two</p><p>three</p>"), "one two <1>three");
        assert_eq!(show("aa<ul><li>bb</li></ul>cc"), "aa <2>bb <1>cc");
        assert_eq!(
            show("aa<table><tr><td>bb</td><td>cc</td></tr><tr><td>dd</td></tr></table>ee"),
            "aa <3>bb <1>cc <2>dd <1>ee"
        );
        assert_eq!(show("<div><p>a</p></div><div>b</div>"), "a <2>b");
        assert_eq!(show("aa</h1>bb"), "aa bb");
        assert_eq!(show("aa</p>bb"), "aa <1>bb");
        assert_eq!(show("aa<span>bb</span>cc"), "aa bb cc");
        assert_eq!(show("a<b>b</b>c"), "abc");
        assert_eq!(
            show("<a href=\"x y\">link</a> <img alt=\"pic\"> <B>up</B>"),
            "link(outlink) <1>pic up"
        );
        assert_eq!(show("<title>a</title>b<title>c</title>d"), "a(title) <1>bd");
        assert_eq!(
            show("<html><head><meta name=x content=y><title>t</title></head><body>b"),
            "t(title) <2>b"
        );
        assert_eq!(show("<b>a</b> b c d e f"), "a bcdef");
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("a &amp; b &lt;c&gt; &eacute; &#65; &#x62;"),
            "a & b <c> é A b"
        );
        assert_eq!(
            decode_entities("&notanentity; f&ampg h&ltx &#0; &bogus;"),
            "¬anentity; f&g h<x &\t0 &bogus;"
        );
        assert_eq!(decode_entities("&#1234567;"), "\t");
    }

    #[test]
    fn font_sizes_fitted() {
        let fs = |html: &str| -> Vec<u8> { tokenize(html).iter().map(|t| t.font_size).collect() };
        assert_eq!(fs("plain words here"), [3, 3, 3]);
        assert_eq!(fs("<b>Hi</b> there"), [3, 2]);
        assert_eq!(fs("<font size=7>a</font> b"), [4, 1]);
        assert_eq!(fs("<font size=1>a</font> b"), [1, 4]);
        assert_eq!(
            fs("<big>a</big> <small>b</small> <font size=5>c</font> <font size=1>d</font> e"),
            [4, 2, 5, 1, 3]
        );
    }

    #[test]
    fn snippet_text() {
        let text = |h: &str| {
            snippet_source(h)
                .0
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(
            text("<title>t</title><p>brown</p><p>fox</p>"),
            "brown. fox."
        );
        assert_eq!(
            text("fox<ol><li>brown</li><li>cat</li></ol>end"),
            "fox: brown; cat. end"
        );
        assert_eq!(
            text("fox<table><tr><td>brown</td><td>cat</td></tr></table>"),
            "fox brown, cat."
        );
        assert_eq!(
            text("fox. <p>brown</p> <!-- c --><script>x</script>a &amp; b"),
            "fox. brown. a & b"
        );
        assert_eq!(text("fox<span>brown</span>"), "foxbrown");
        // The closing `.` of the last paragraph sits at its start tag.
        assert_eq!(
            snippet_source("fox<p>brown</p>"),
            (
                "fox brown.".to_string(),
                vec![0, 1, 2, 3, 6, 7, 8, 9, 10, 3],
                vec![]
            )
        );
        // `span` joins the text but still ends a word; `b` doesn't, nor does an `a` without href.
        assert_eq!(
            snippet_source("fox<span>b<b>r</b>own</span>").2,
            vec![3, 21]
        );
        assert_eq!(snippet_source("x<a>y</a><a href=z>w</a>").2, vec![9, 20]);
    }
}
