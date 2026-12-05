//! Rebuild equations from a PDF's text layer, offline and without AI.
//!
//! PDFs made from Word (and similar tools) keep every maths symbol as text, with a
//! position and a size, plus thin filled bars for fraction lines and square-root tops.
//! From that we rebuild LaTeX:
//! - smaller glyphs that sit higher or lower than their neighbours become `^{…}` / `_{…}`,
//! - glyphs stacked above and below a thin bar become `\frac{…}{…}`,
//! - a bar over glyphs, just right of a radical sign, becomes `\sqrt{…}`,
//! - maths letters (𝑥, 𝒙, 𝛼 …) become ordinary LaTeX letters. Word's export often
//!   maps each of them to two characters (𝑥𝑥); the copy is dropped.
//!
//! Only pages that contain maths are rebuilt; the rest keep the plain text extraction.
//! Layouts this can't understand (matrices, big operators with limits, …) come out as
//! flat but readable LaTeX; "Fix equations with AI" remains the accurate option.

use pdf_extract::{ColorSpace, MediaBox, OutputDev, OutputError, Path, PathOp, Transform};

#[derive(Clone, Debug)]
pub struct Glyph {
    pub x: f64,
    pub y: f64,
    pub size: f64,
    /// Advance width in points.
    pub adv: f64,
    pub text: String,
    /// A space character came just before this glyph.
    pub space_before: bool,
}

impl Glyph {
    fn right(&self) -> f64 {
        self.x + self.adv
    }
    fn cx(&self) -> f64 {
        self.x + self.adv / 2.0
    }
}

/// A thin filled horizontal rectangle: a fraction line or the top of a square root.
#[derive(Clone, Copy, Debug)]
pub struct Bar {
    pub x: f64,
    pub y: f64,
    pub w: f64,
}

impl Bar {
    fn right(&self) -> f64 {
        self.x + self.w
    }
}

#[derive(Default, Debug)]
pub struct PageLayout {
    pub glyphs: Vec<Glyph>,
    pub bars: Vec<Bar>,
}

#[derive(Default)]
struct Collector {
    pages: Vec<PageLayout>,
    pending_space: bool,
}

impl OutputDev for Collector {
    fn begin_page(&mut self, _: u32, _: &MediaBox, _: Option<(f64, f64, f64, f64)>) -> Result<(), OutputError> {
        self.pages.push(PageLayout::default());
        self.pending_space = false;
        Ok(())
    }
    fn end_page(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn output_character(&mut self, trm: &Transform, width: f64, _: f64, font_size: f64, ch: &str) -> Result<(), OutputError> {
        if ch.trim().is_empty() {
            self.pending_space = true;
            return Ok(());
        }
        let v = trm.transform_vector(euclid::vec2(font_size, font_size));
        let size = (v.x * v.y).abs().sqrt();
        if let Some(page) = self.pages.last_mut() {
            page.glyphs.push(Glyph {
                x: trm.m31,
                y: trm.m32,
                size,
                adv: width * size,
                text: ch.to_string(),
                space_before: std::mem::take(&mut self.pending_space),
            });
        }
        Ok(())
    }
    fn begin_word(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn end_word(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn end_line(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn fill(&mut self, ctm: &Transform, _: &ColorSpace, _: &[f64], path: &Path) -> Result<(), OutputError> {
        let Some(page) = self.pages.last_mut() else { return Ok(()) };
        for op in &path.ops {
            if let PathOp::Rect(x, y, w, h) = *op {
                let p = ctm.transform_point(euclid::point2(x, y));
                let q = ctm.transform_point(euclid::point2(x + w, y + h));
                let (x0, x1) = (p.x.min(q.x), p.x.max(q.x));
                let (y0, y1) = (p.y.min(q.y), p.y.max(q.y));
                let (w, h) = (x1 - x0, y1 - y0);
                if (0.2..1.8).contains(&h) && w > 2.0 && w < 400.0 {
                    page.bars.push(Bar { x: x0, y: (y0 + y1) / 2.0, w });
                }
            }
        }
        Ok(())
    }
}

/// Read glyph positions and thin bars for every page.
pub fn layout(bytes: &[u8]) -> Option<Vec<PageLayout>> {
    std::panic::catch_unwind(|| {
        let doc = pdf_extract::Document::load_mem(bytes).ok()?;
        let mut c = Collector::default();
        pdf_extract::output_doc(&doc, &mut c).ok()?;
        for p in &mut c.pages {
            fix_default_widths(&mut p.glyphs);
        }
        Some(c.pages)
    })
    .ok()
    .flatten()
}

/// Some embedded maths fonts have no width for certain glyphs (often digits), so the
/// PDF reader assumes 1 em and every later glyph in that string drifts right. Undo it:
/// give those glyphs a typical width and shift the glyphs that were placed after them,
/// for as long as they were chained (positioned by width rather than absolutely).
fn fix_default_widths(glyphs: &mut [Glyph]) {
    const TYPICAL: f64 = 0.5; // em; Cambria Math digits are about 0.5 em
    let mut shift = 0.0;
    for k in 0..glyphs.len() {
        if k > 0 {
            let (prev, cur) = (&glyphs[k - 1], &glyphs[k]);
            // The reported position of `cur` (before our shift) follows on from `prev`?
            let prev_x = prev.x + shift;
            let chained = (cur.y - prev.y).abs() < 0.01 && (cur.x - (prev_x + prev.adv)).abs() < 0.3;
            if !chained {
                shift = 0.0;
            }
        }
        let g = &mut glyphs[k];
        g.x -= shift;
        if (g.adv - g.size).abs() < 1e-6 && is_compatible(&g.text) {
            let fixed = TYPICAL * g.size;
            shift += g.adv - fixed;
            g.adv = fixed;
        }
    }
}

// ------------------------------------------------------------------ characters

const MATH_ALNUM: std::ops::RangeInclusive<u32> = 0x1D400..=0x1D7FF;

/// Word's PDF export maps each maths glyph to its character twice ("𝑥𝑥"); keep one.
fn dedupe(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() == 2 && chars[0] == chars[1] && (MATH_ALNUM.contains(&(chars[0] as u32)) || chars[0] == 'ℎ') {
        return chars[0].to_string();
    }
    text.to_string()
}

fn greek_name(c: char) -> Option<&'static str> {
    Some(match c {
        'α' => "\\alpha ", 'β' => "\\beta ", 'γ' => "\\gamma ", 'δ' => "\\delta ", 'ε' => "\\varepsilon ",
        'ϵ' => "\\epsilon ", 'ζ' => "\\zeta ", 'η' => "\\eta ", 'θ' => "\\theta ", 'ϑ' => "\\vartheta ",
        'ι' => "\\iota ", 'κ' => "\\kappa ", 'ϰ' => "\\varkappa ", 'λ' => "\\lambda ", 'μ' => "\\mu ",
        'ν' => "\\nu ", 'ξ' => "\\xi ", 'ο' => "o", 'π' => "\\pi ", 'ϖ' => "\\varpi ", 'ρ' => "\\rho ",
        'ϱ' => "\\varrho ", 'σ' => "\\sigma ", 'ς' => "\\varsigma ", 'τ' => "\\tau ", 'υ' => "\\upsilon ",
        'φ' => "\\varphi ", 'ϕ' => "\\phi ", 'χ' => "\\chi ", 'ψ' => "\\psi ", 'ω' => "\\omega ",
        'Γ' => "\\Gamma ", 'Δ' => "\\Delta ", 'Θ' | 'ϴ' => "\\Theta ", 'Λ' => "\\Lambda ", 'Ξ' => "\\Xi ",
        'Π' => "\\Pi ", 'Σ' => "\\Sigma ", 'Υ' => "\\Upsilon ", 'Φ' => "\\Phi ", 'Ψ' => "\\Psi ", 'Ω' => "\\Omega ",
        'Α' => "A", 'Β' => "B", 'Ε' => "E", 'Ζ' => "Z", 'Η' => "H", 'Ι' => "I", 'Κ' => "K", 'Μ' => "M",
        'Ν' => "N", 'Ο' => "O", 'Ρ' => "P", 'Τ' => "T", 'Χ' => "X",
        '∇' => "\\nabla ", '∂' => "\\partial ",
        _ => return None,
    })
}

/// A character from the Mathematical Alphanumeric Symbols block -> LaTeX.
fn math_alnum(c: char) -> Option<String> {
    let cp = c as u32;
    if (0x1D400..=0x1D6A3).contains(&cp) {
        let i = cp - 0x1D400;
        let (style, n) = (i / 52, i % 52);
        let letter = if n < 26 { (b'A' + n as u8) as char } else { (b'a' + (n - 26) as u8) as char };
        // Bold and italic are just Word's styling; keeping them makes read-aloud say
        // "bold italic r". Script, fraktur and double-struck letters mean something.
        let wrap = match style {
            3 | 4 if letter.is_ascii_uppercase() => "\\mathcal",
            5 | 7 => "\\mathfrak",
            6 => "\\mathbb",
            8 => "\\mathsf",
            12 => "\\mathtt",
            _ => "",
        };
        return Some(if wrap.is_empty() { letter.to_string() } else { format!("{wrap}{{{letter}}}") });
    }
    if (0x1D6A8..=0x1D7C9).contains(&cp) {
        const SET: &str = "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡϴΣΤΥΦΧΨΩ∇αβγδεζηθικλμνξοπρςστυφχψω∂ϵϑϰϕϱϖ";
        let i = (cp - 0x1D6A8) as usize;
        let (style, n) = (i / 58, i % 58);
        let g = SET.chars().nth(n)?;
        let name = greek_name(g)?.trim_end().to_string();
        let _ = style;
        return Some(format!("{name} "));
    }
    if (0x1D7CE..=0x1D7FF).contains(&cp) {
        let d = (b'0' + ((cp - 0x1D7CE) % 10) as u8) as char;
        return Some(if (0x1D7D8..0x1D7E2).contains(&cp) { format!("\\mathbb{{{d}}}") } else { d.to_string() });
    }
    None
}

fn char_latex(c: char) -> String {
    if let Some(s) = math_alnum(c) {
        return s;
    }
    if let Some(s) = greek_name(c) {
        return s.to_string();
    }
    let s = match c {
        '−' | '–' => "-",
        '±' => "\\pm ", '∓' => "\\mp ", '×' => "\\times ", '÷' => "\\div ", '·' | '⋅' | '∙' => "\\cdot ",
        '≤' | '⩽' => "\\le ", '≥' | '⩾' => "\\ge ", '≠' => "\\ne ", '≈' => "\\approx ", '∼' | '~' => "\\sim ",
        '≡' => "\\equiv ", '∝' => "\\propto ", '∞' => "\\infty ", '→' => "\\to ", '←' => "\\leftarrow ",
        '⇒' => "\\Rightarrow ", '⇔' => "\\Leftrightarrow ", '∑' => "\\sum ", '∏' => "\\prod ", '∫' => "\\int ",
        '∮' => "\\oint ", '√' => "\\surd ", '′' => "\\prime ", '″' => "\\prime\\prime ", '°' => "^{\\circ}",
        '∈' => "\\in ", '∉' => "\\notin ", '⊂' => "\\subset ", '⊆' => "\\subseteq ", '∪' => "\\cup ", '∩' => "\\cap ",
        '∀' => "\\forall ", '∃' => "\\exists ", '…' | '⋯' => "\\ldots ", '⟨' => "\\langle ", '⟩' => "\\rangle ",
        '‖' => "\\| ", '∠' => "\\angle ", '△' => "\\triangle ", '∘' => "\\circ ", 'ℏ' => "\\hbar ", 'ℎ' => "h",
        '∗' => "*", '⁄' => "/", '{' => "\\{", '}' => "\\}", '%' => "\\%", '#' => "\\#", '&' => "\\&",
        '$' => "\\$", '_' => "\\_", '\\' => "\\backslash ", '^' => "\\hat{}", '"' => "''",
        _ => return c.to_string(),
    };
    s.to_string()
}

fn text_latex(text: &str) -> String {
    dedupe(text).chars().map(char_latex).collect()
}

/// Characters that only appear in Word-style maths (or are unmistakably mathematical).
fn is_core(text: &str) -> bool {
    text.chars().any(|c| {
        MATH_ALNUM.contains(&(c as u32))
            || matches!(c, 'ℎ' | '√' | '±' | '∓' | '×' | '÷' | '≤' | '≥' | '≠' | '≈' | '∑' | '∏' | '∫' | '∂' | '∇' | '∞' | '′' | '−' | '⋅' | '∝' | '≡' | '\u{FFFD}')
    })
}

/// Characters that can sit inside an equation next to the core ones.
fn is_compatible(text: &str) -> bool {
    is_core(text) || text.chars().all(|c| c.is_ascii_digit() || "=+()[]{}/<>.,|!'*".contains(c))
}

// ------------------------------------------------------------------ equation layout

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Operand,
    Operator,
    Open,
    Close,
    /// A glyph with no Unicode mapping: a big bracket (or a radical without a bar).
    Unknown,
}

#[derive(Clone, Debug)]
struct Atom {
    x: f64,
    right: f64,
    y: f64,
    size: f64,
    latex: String,
    kind: Kind,
    is_frac: bool,
}

fn kind_of(text: &str) -> Kind {
    let t = dedupe(text);
    match t.as_str() {
        "\u{FFFD}" => Kind::Unknown,
        "(" | "[" | "{" | "⟨" => Kind::Open,
        ")" | "]" | "}" | "⟩" => Kind::Close,
        "=" | "+" | "-" | "−" | "±" | "∓" | "×" | "÷" | "<" | ">" | "≤" | "≥" | "≠" | "≈" | "≡" | "∝" | "→" | "," | "⋅" | "·" | "∼" => Kind::Operator,
        _ => Kind::Operand,
    }
}

fn extent<'a>(gs: impl Iterator<Item = &'a Glyph>) -> (f64, f64) {
    gs.fold((f64::MAX, f64::MIN), |(a, b), g| (a.min(g.x), b.max(g.right())))
}

/// Parse a group of glyphs and bars into LaTeX. Returns the LaTeX and the group's baseline.
pub fn parse(glyphs: &[Glyph], bars: &[Bar]) -> (String, f64) {
    let atoms = build_atoms(glyphs, bars);
    arrange(atoms)
}

fn build_atoms(glyphs: &[Glyph], bars: &[Bar]) -> Vec<Atom> {
    let main = glyphs.iter().map(|g| g.size).fold(1.0, f64::max);
    let mut used = vec![false; glyphs.len()];
    let mut bar_used = vec![false; bars.len()];
    let mut atoms = Vec::new();
    let mut order: Vec<usize> = (0..bars.len()).collect();
    order.sort_by(|&a, &b| bars[b].w.total_cmp(&bars[a].w)); // outermost first

    for &bi in &order {
        if bar_used[bi] {
            continue;
        }
        let b = bars[bi];
        let within = |x0: f64, x1: f64| x0 >= b.x - 1.0 && x1 <= b.right() + 1.0;
        let pick = |up: bool, reach: f64, used: &[bool]| -> Vec<usize> {
            (0..glyphs.len())
                .filter(|&i| !used[i] && glyphs[i].cx() >= b.x - 1.5 && glyphs[i].cx() <= b.right() + 1.5)
                .filter(|&i| {
                    let dy = glyphs[i].y - b.y;
                    if up { dy > 0.0 && dy < reach } else { dy < 0.0 && -dy < reach }
                })
                .collect()
        };
        let pick_bars = |up: bool, reach: f64, bar_used: &[bool]| -> Vec<usize> {
            (0..bars.len())
                .filter(|&j| j != bi && !bar_used[j] && within(bars[j].x, bars[j].right()))
                .filter(|&j| {
                    let dy = bars[j].y - b.y;
                    if up { dy > 0.0 && dy < reach } else { dy < 0.0 && -dy < reach }
                })
                .collect()
        };
        let above = pick(true, 1.25 * main, &used);
        let below = pick(false, 1.4 * main, &used);
        let centred = |idx: &[usize]| {
            let (x0, x1) = extent(idx.iter().map(|&i| &glyphs[i]));
            ((x0 + x1) / 2.0 - (b.x + b.right()) / 2.0).abs() < (0.2 * b.w).max(2.5)
        };
        if !above.is_empty() && !below.is_empty() && centred(&above) && centred(&below) {
            let bars_above = pick_bars(true, 1.25 * main, &bar_used);
            let bars_below = pick_bars(false, 1.4 * main, &bar_used);
            let sub = |idx: &[usize], bidx: &[usize]| {
                let gs: Vec<Glyph> = idx.iter().map(|&i| glyphs[i].clone()).collect();
                let bs: Vec<Bar> = bidx.iter().map(|&j| bars[j]).collect();
                parse(&gs, &bs).0
            };
            let num = sub(&above, &bars_above);
            let den = sub(&below, &bars_below);
            let size = above.iter().chain(&below).map(|&i| glyphs[i].size).fold(0.0, f64::max);
            for &i in above.iter().chain(&below) {
                used[i] = true;
            }
            for &j in bars_above.iter().chain(&bars_below) {
                bar_used[j] = true;
            }
            bar_used[bi] = true;
            atoms.push(Atom { x: b.x, right: b.right(), y: b.y - 0.25 * size, size, latex: format!("\\frac{{{num}}}{{{den}}}"), kind: Kind::Operand, is_frac: true });
            continue;
        }
        // Square root: a radical sign just left of the bar, contents underneath
        // (down to a little below the radical's baseline, to include denominators).
        let radical = (0..glyphs.len()).find(|&i| {
            let g = &glyphs[i];
            !used[i] && matches!(dedupe(&g.text).as_str(), "\u{FFFD}" | "√") && g.y < b.y && (b.x - g.right()).abs() < 0.35 * g.size.max(main * 0.7)
        });
        let reach = radical.map_or(0.0, |r| b.y - (glyphs[r].y - 0.9 * main));
        let below = pick(false, reach, &used);
        if let (Some(r), false) = (radical, below.is_empty()) {
            let bars_below = pick_bars(false, reach, &bar_used);
            let gs: Vec<Glyph> = below.iter().map(|&i| glyphs[i].clone()).collect();
            let bs: Vec<Bar> = bars_below.iter().map(|&j| bars[j]).collect();
            let inner = parse(&gs, &bs).0;
            for &i in &below {
                used[i] = true;
            }
            for &j in &bars_below {
                bar_used[j] = true;
            }
            used[r] = true;
            bar_used[bi] = true;
            let g = &glyphs[r];
            atoms.push(Atom { x: g.x, right: b.right(), y: g.y, size: g.size, latex: format!("\\sqrt{{{inner}}}"), kind: Kind::Operand, is_frac: false });
        }
    }
    for (i, g) in glyphs.iter().enumerate() {
        if !used[i] {
            atoms.push(Atom { x: g.x, right: g.right(), y: g.y, size: g.size, latex: text_latex(&g.text), kind: kind_of(&g.text), is_frac: false });
        }
    }
    atoms.sort_by(|a, b| a.x.total_cmp(&b.x));
    atoms
}

#[derive(PartialEq, Clone, Copy)]
enum Level {
    Normal,
    Sup,
    Sub,
}

/// Lay atoms out left to right, turning raised/lowered small ones into scripts.
fn arrange(atoms: Vec<Atom>) -> (String, f64) {
    if atoms.is_empty() {
        return (String::new(), 0.0);
    }
    let main = atoms.iter().filter(|a| !a.is_frac).map(|a| a.size).fold(0.0, f64::max);
    let main = if main > 0.0 { main } else { atoms.iter().map(|a| a.size).fold(1.0, f64::max) };
    // Baseline: the most common y among full-size atoms.
    let mut ys: Vec<f64> = atoms.iter().filter(|a| a.size >= 0.88 * main && !a.is_frac).map(|a| (a.y * 2.0).round() / 2.0).collect();
    if ys.is_empty() {
        ys = atoms.iter().map(|a| a.y).collect();
    }
    let base = mode(&ys);

    let level = |a: &Atom, prev: Option<&Atom>| -> Level {
        let dy = a.y - base;
        if a.is_frac {
            // A small fraction right after ")" or a number is an exponent.
            let after_base = prev.is_some_and(|p| p.kind == Kind::Close || p.latex.chars().last().is_some_and(|c| c.is_ascii_digit()));
            return if a.size < 0.88 * main && after_base && dy > -0.1 * main { Level::Sup } else { Level::Normal };
        }
        if a.size < 0.88 * main {
            if dy > 0.12 * main {
                return Level::Sup;
            }
            if dy < -0.08 * main {
                return Level::Sub;
            }
        }
        Level::Normal
    };

    let mut out = String::new();
    let mut prev_kind: Option<Kind> = None;
    let mut prev_right: Option<f64> = None;
    // Open brackets, innermost last: true for a big (auto-sized) one.
    let mut open: Vec<bool> = Vec::new();
    let mut i = 0;
    let mut last_normal: Option<usize> = None;
    while i < atoms.len() {
        let a = &atoms[i];
        let lv = level(a, last_normal.map(|k| &atoms[k]));
        if lv == Level::Normal {
            if let Some(r) = prev_right {
                if a.x - r > 1.0 * main {
                    out.push_str("\\qquad ");
                }
            }
            let mut latex = a.latex.clone();
            let mut kind = a.kind;
            if kind == Kind::Unknown {
                // Unmapped glyph: a big bracket. Opening unless it follows an operand.
                let closes = open.last() == Some(&true) && matches!(prev_kind, Some(Kind::Operand) | Some(Kind::Close));
                if closes {
                    open.pop();
                    kind = Kind::Close;
                    latex = "\\right)".into();
                } else {
                    open.push(true);
                    kind = Kind::Open;
                    latex = "\\left(".into();
                }
            } else if kind == Kind::Open {
                open.push(false);
            } else if kind == Kind::Close && open.last() == Some(&false) {
                open.pop();
            }
            out.push_str(&latex);
            prev_kind = Some(kind);
            prev_right = Some(a.right);
            last_normal = Some(i);
            i += 1;
            continue;
        }
        // Gather the scripts that follow, split into sub- and superscripts.
        let mut sup = Vec::new();
        let mut sub = Vec::new();
        while i < atoms.len() {
            let lv = level(&atoms[i], last_normal.map(|k| &atoms[k]));
            match lv {
                Level::Normal => break,
                Level::Sup => sup.push(atoms[i].clone()),
                Level::Sub => sub.push(atoms[i].clone()),
            }
            prev_right = Some(prev_right.unwrap_or(atoms[i].right).max(atoms[i].right));
            i += 1;
        }
        if out.is_empty() || out.ends_with(' ') && prev_kind != Some(Kind::Operand) {
            out.push_str("{}");
        }
        if !sub.is_empty() {
            out.push_str(&format!("_{{{}}}", arrange(sub).0.trim()));
        }
        if !sup.is_empty() {
            out.push_str(&format!("^{{{}}}", arrange(sup).0.trim()));
        }
        prev_kind = Some(Kind::Operand);
    }
    // Close whatever is still open, so KaTeX never fails on a guess.
    while let Some(big) = open.pop() {
        out.push_str(if big { "\\right)" } else { ")" });
    }
    (out.trim().to_string(), base)
}

fn mode(v: &[f64]) -> f64 {
    let mut best = (v[0], 0);
    for &a in v {
        let n = v.iter().filter(|&&b| (a - b).abs() < 0.6).count();
        if n > best.1 {
            best = (a, n);
        }
    }
    best.0
}

// ------------------------------------------------------------------ pages

enum Item {
    Text(Glyph),
    Math { latex: String, x: f64, right: f64, y: f64, size: f64, space_before: bool },
}

impl Item {
    fn y(&self) -> f64 {
        match self {
            Item::Text(g) => g.y,
            Item::Math { y, .. } => *y,
        }
    }
    fn size(&self) -> f64 {
        match self {
            Item::Text(g) => g.size,
            Item::Math { size, .. } => *size,
        }
    }
}

/// Does this page have maths worth rebuilding?
pub fn page_has_maths(p: &PageLayout) -> bool {
    p.glyphs.iter().any(|g| is_core(&g.text) && dedupe(&g.text) != "\u{FFFD}")
}

/// A picture to place on the page: its top and bottom edge (PDF y, upwards) and the
/// Markdown path of the saved image.
pub struct Picture {
    pub top: f64,
    pub bottom: f64,
    pub path: String,
}

/// Find the equations on a page (in reading order) and turn the page into Markdown,
/// with each picture placed before the first line that starts below its top edge.
pub fn page_markdown(p: &PageLayout, pictures: &[Picture]) -> String {
    let gs = &p.glyphs;
    let near_bar = |g: &Glyph| p.bars.iter().any(|b| g.cx() >= b.x - 1.0 && g.cx() <= b.right() + 1.0 && (g.y - b.y).abs() < 2.0 * g.size.max(8.0));
    // 1. Maths runs: stretches (in content order) of maths-compatible glyphs containing a core one.
    let mut items: Vec<Item> = Vec::new();
    let mut i = 0;
    while i < gs.len() {
        if !is_compatible(&gs[i].text) {
            items.push(Item::Text(gs[i].clone()));
            i += 1;
            continue;
        }
        let start = i;
        let base_y = gs[i].y;
        let size = gs[i].size;
        let mut j = i;
        while j < gs.len() && is_compatible(&gs[j].text) {
            let g = &gs[j];
            // A full-size glyph well below the run, not part of a fraction: next line.
            if j > start && g.y < base_y - 1.0 * size && g.size >= 0.88 * size && !near_bar(g) {
                break;
            }
            if j > start && g.y > base_y + 1.6 * size && !near_bar(g) {
                break;
            }
            j += 1;
        }
        let run = &gs[start..j];
        let Some(first_core) = run.iter().position(|g| is_core(&g.text)) else {
            for g in run {
                items.push(Item::Text(g.clone()));
            }
            i = j;
            continue;
        };
        // Numbers before the maths, separated from it by a space, are ordinary text.
        let mut lead = first_core;
        while lead > 0 && !run[lead].space_before {
            lead -= 1;
        }
        let lead = if run[lead].space_before || lead == 0 { lead } else { first_core };
        let lead = if lead == 0 { 0 } else { lead };
        let mut end = run.len();
        while end > first_core + 1 && matches!(run[end - 1].text.as_str(), "." | "," | ";" | ":") {
            end -= 1;
        }
        for g in &run[..lead] {
            items.push(Item::Text(g.clone()));
        }
        let eq = &run[lead..end];
        let (x0, x1) = extent(eq.iter());
        let bars: Vec<Bar> = p
            .bars
            .iter()
            .copied()
            .filter(|b| b.x >= x0 - 12.0 && b.right() <= x1 + 2.0 && eq.iter().any(|g| (g.y - b.y).abs() < 2.0 * g.size))
            .collect();
        let (latex, base) = parse(eq, &bars);
        let size = eq.iter().map(|g| g.size).fold(0.0, f64::max);
        if !latex.is_empty() {
            items.push(Item::Math { latex, x: x0, right: x1, y: base, size, space_before: eq[0].space_before });
        }
        for g in &run[end..] {
            items.push(Item::Text(g.clone()));
        }
        i = j;
    }

    // 2. Lines, then paragraphs.
    struct Line {
        y: f64,
        size: f64,
        parts: Vec<(bool, String)>, // (is_maths, content)
    }
    let mut lines: Vec<Line> = Vec::new();
    let mut prev_right: Option<f64> = None;
    for it in items {
        let (y, size) = (it.y(), it.size().max(1.0));
        let new_line = lines.last().is_none_or(|l| (y - l.y).abs() > 0.6 * l.size.max(size));
        if new_line {
            lines.push(Line { y, size, parts: Vec::new() });
            prev_right = None;
        }
        let line = lines.last_mut().unwrap();
        line.size = line.size.max(size);
        match it {
            Item::Text(g) => {
                let gap = prev_right.is_some_and(|r| g.x - r > 0.22 * g.size);
                let text = g.text.replace('\u{FFFD}', "");
                match line.parts.last_mut() {
                    Some((false, s)) => {
                        if (g.space_before || gap) && !s.ends_with(' ') {
                            s.push(' ');
                        }
                        s.push_str(&text);
                    }
                    _ => line.parts.push((false, if (g.space_before || gap) && !line.parts.is_empty() { format!(" {text}") } else { text })),
                }
                prev_right = Some(g.right());
            }
            Item::Math { latex, x, right, space_before, .. } => {
                let gap = prev_right.is_some_and(|r| x - r > 0.22 * size);
                if (space_before || gap) && !line.parts.is_empty() {
                    if let Some((false, s)) = line.parts.last_mut() {
                        if !s.ends_with(' ') {
                            s.push(' ');
                        }
                    } else {
                        line.parts.push((false, " ".into()));
                    }
                }
                line.parts.push((true, latex));
                prev_right = Some(right);
            }
        }
    }

    let label = regex::Regex::new(r"^\s*(\(\s*\d+(\.\d+)*\s*\)|(Equation|Eq\.?)\s*\d+(\.\d+)*)\s*$").unwrap();
    let mut out = String::new();
    let mut para = String::new();
    let mut prev_y: Option<(f64, f64)> = None;
    let flush = |para: &mut String, out: &mut String| {
        let t = para.trim();
        if !t.is_empty() {
            out.push_str(t);
            out.push_str("\n\n");
        }
        para.clear();
    };
    let mut pics: Vec<&Picture> = pictures.iter().collect();
    pics.sort_by(|a, b| b.top.total_cmp(&a.top));
    let mut pics = pics.into_iter().peekable();
    let picture_md = |pic: &Picture| format!("![]({})\n\n", pic.path);
    for l in &lines {
        // Pictures that start above this line come first. (Text beside a picture,
        // e.g. a caption to its right, follows it.)
        if pics.peek().is_some_and(|pic| pic.top > l.y + 0.8 * l.size) {
            flush(&mut para, &mut out);
            prev_y = None;
            while let Some(pic) = pics.next_if(|pic| pic.top > l.y + 0.8 * l.size) {
                out.push_str(&picture_md(pic));
            }
        }
        let maths: Vec<&String> = l.parts.iter().filter(|(m, _)| *m).map(|(_, s)| s).collect();
        let text: String = l.parts.iter().filter(|(m, _)| !*m).map(|(_, s)| s.as_str()).collect();
        let display = !maths.is_empty() && (text.trim().is_empty() || label.is_match(&text)) && l.parts.first().is_some_and(|(m, s)| *m || s.trim().is_empty());
        if display {
            flush(&mut para, &mut out);
            out.push_str(&format!("$${}$$\n\n", maths.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" \\qquad ")));
            if !text.trim().is_empty() {
                out.push_str(&format!("*{}*\n\n", escape_md(text.trim())));
            }
            prev_y = None;
            continue;
        }
        if let Some((py, ps)) = prev_y {
            let gap = py - l.y;
            if gap > 1.5 * ps.max(l.size) || gap < -0.5 * l.size {
                flush(&mut para, &mut out);
            }
        }
        if !para.is_empty() && !para.ends_with(' ') {
            para.push(' ');
        }
        for (m, s) in &l.parts {
            if *m {
                para.push_str(&format!("${}$", s));
            } else {
                para.push_str(&escape_md(s));
            }
        }
        prev_y = Some((l.y, l.size));
    }
    flush(&mut para, &mut out);
    for pic in pics {
        out.push_str(&picture_md(pic));
    }
    out
}

/// Escape text so Markdown treats it literally.
pub fn escape_md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\`*_[]<>$#|~^@".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    // A paragraph starting "1." or "-" would become a list.
    let trimmed = out.trim_start();
    if trimmed.starts_with(['-', '+']) {
        return format!("\\{trimmed}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(x: f64, y: f64, size: f64, text: &str) -> Glyph {
        Glyph { x, y, size, adv: 0.55 * size, text: text.into(), space_before: false }
    }

    #[test]
    fn maps_and_dedupes_maths_letters() {
        assert_eq!(text_latex("𝑥𝑥"), "x");
        assert_eq!(text_latex("𝒓𝒓"), "r");
        assert_eq!(text_latex("ℝ"), "ℝ");
        assert_eq!(text_latex("𝔸"), "\\mathbb{A}");
        assert_eq!(text_latex("𝛼𝛼"), "\\alpha ");
        assert_eq!(text_latex("𝟐𝟐"), "2");
        assert_eq!(text_latex("−"), "-");
    }

    #[test]
    fn rebuilds_a_fraction_of_powers() {
        // y = x²/k²  laid out like Word: bar between numerator and denominator.
        let glyphs = vec![
            g(100.0, 400.0, 12.0, "𝑦𝑦"),
            g(110.0, 400.0, 12.0, "="),
            g(122.0, 409.0, 12.0, "𝑥𝑥"),
            g(129.0, 413.5, 8.5, "2"),
            g(122.0, 392.0, 12.0, "𝑘𝑘"),
            g(129.0, 395.5, 8.5, "2"),
        ];
        let bars = vec![Bar { x: 121.5, y: 403.0, w: 12.5 }];
        assert_eq!(parse(&glyphs, &bars).0, "y=\\frac{x^{2}}{k^{2}}");
    }

    #[test]
    fn rebuilds_subscripts_and_square_roots() {
        // d = a₀ − √(b² − c)
        let glyphs = vec![
            g(100.0, 400.0, 12.0, "𝑑𝑑"),
            g(110.0, 400.0, 12.0, "="),
            g(120.0, 400.0, 12.0, "𝑎𝑎"),
            g(126.0, 397.6, 8.5, "0"),
            g(133.0, 400.0, 12.0, "−"),
            g(143.0, 400.5, 12.0, "\u{FFFD}"),
            g(152.0, 400.0, 12.0, "𝑏𝑏"),
            g(158.0, 404.4, 8.5, "2"),
            g(165.0, 400.0, 12.0, "−"),
            g(175.0, 400.0, 12.0, "𝑐𝑐"),
        ];
        let bars = vec![Bar { x: 149.6, y: 412.0, w: 33.0 }];
        assert_eq!(parse(&glyphs, &bars).0, "d=a_{0}-\\sqrt{b^{2}-c}");
    }

    #[test]
    fn unmapped_brackets_become_sized_pairs() {
        // (a/b)² written with big brackets that have no Unicode mapping
        let glyphs = vec![
            g(100.0, 400.0, 12.0, "\u{FFFD}"),
            g(106.0, 407.0, 8.5, "𝑎𝑎"),
            g(106.0, 394.0, 8.5, "𝑏𝑏"),
            g(114.0, 400.0, 12.0, "\u{FFFD}"),
            g(120.0, 410.0, 8.5, "2"),
        ];
        let bars = vec![Bar { x: 105.5, y: 403.0, w: 6.0 }];
        assert_eq!(parse(&glyphs, &bars).0, "\\left(\\frac{a}{b}\\right)^{2}");
    }

    #[test]
    fn small_fraction_after_a_bracket_is_an_exponent() {
        // (10)^(m/n)
        let glyphs = vec![
            g(100.0, 400.0, 12.0, "("),
            g(105.0, 400.0, 12.0, "1"),
            g(111.0, 400.0, 12.0, "0"),
            g(117.0, 400.0, 12.0, ")"),
            g(124.0, 407.0, 8.5, "𝑚𝑚"),
            g(124.0, 394.0, 8.5, "𝑛𝑛"),
        ];
        let bars = vec![Bar { x: 123.5, y: 403.0, w: 6.0 }];
        assert_eq!(parse(&glyphs, &bars).0, "(10)^{\\frac{m}{n}}");
    }

    #[test]
    fn page_mixes_text_inline_and_display_maths() {
        let mut glyphs = Vec::new();
        let mut x = 72.0;
        for (i, c) in "where".chars().enumerate() {
            glyphs.push(Glyph { space_before: false, ..g(x + i as f64 * 6.0, 500.0, 12.0, &c.to_string()) });
        }
        x += 36.0;
        glyphs.push(Glyph { space_before: true, ..g(x, 500.0, 12.0, "𝑥𝑥") });
        for (i, c) in "is".chars().enumerate() {
            glyphs.push(Glyph { space_before: i == 0, ..g(x + 12.0 + i as f64 * 6.0, 500.0, 12.0, &c.to_string()) });
        }
        // Display equation on its own line, with a label.
        glyphs.push(g(200.0, 460.0, 12.0, "𝑥𝑥"));
        glyphs.push(g(207.0, 464.4, 8.5, "2"));
        glyphs.push(g(214.0, 460.0, 12.0, "="));
        glyphs.push(g(226.0, 460.0, 12.0, "1"));
        for (i, c) in "Equation 1".chars().enumerate() {
            if c != ' ' {
                glyphs.push(Glyph { space_before: i == 9, ..g(400.0 + i as f64 * 6.0, 460.0, 12.0, &c.to_string()) });
            }
        }
        let pictures = [Picture { top: 480.0, bottom: 470.0, path: "media/p1.png".into() }];
        let md = page_markdown(&PageLayout { glyphs, bars: vec![] }, &pictures);
        let (pic, eq) = (md.find("![](media/p1.png)").expect("picture"), md.find("$$x^{2}").unwrap());
        assert!(md.find("where").unwrap() < pic && pic < eq, "picture goes between the lines: {md}");
        assert!(md.contains("where $x$ is"), "{md}");
        assert!(md.contains("$$x^{2}=1$$"), "{md}");
        assert!(md.contains("*Equation 1*"), "{md}");
    }
}
