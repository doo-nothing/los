//! # vox — a formant singing voice
//!
//! A source–filter speech synthesizer that *sings*. A glottal saw (plus
//! aspiration noise) excites a bank of three resonant formant filters; the
//! formant centers are what your ear reads as a vowel. Drive it from a
//! sequencer track and it sings the melody; give it a `lyric` line and it
//! steps one syllable per note, shaping each vowel and articulating the
//! leading consonant — so a plain melody comes out as words.
//!
//! It implements the module contract documented in
//! [`crate::modules::template`] (the worked example) and DESIGN.md §9–§11:
//! one process, one tmux pane, an audio ringbuffer the mixer discovers, a
//! claimed modbus channel for the amp envelope, note input over the event
//! ring, and the house vi editing grammar.
//!
//! ## The voice, in one paragraph
//!
//! Pitch sets the glottal buzz frequency (sequencer notes override the
//! knob). `vowel` morphs the formants a→e→i→o→u; `tract` shifts every
//! formant together (a shorter tract → a smaller, brighter speaker);
//! `vibrato` is the singer's wobble; `breath` mixes vowel-colored
//! aspiration into the source. A gate-driven amp envelope gives every note
//! a soft swell and a release tail, so notes sung over a rest ring on
//! naturally. The amp envelope is published as `vox/<i>/env` for patching.
//!
//! ## Singing words
//!
//! `:set lyric happy birthday to you …` — plain English. The line is
//! auto-syllabified (a singing heuristic: one syllable per vowel group,
//! consonants by the maximal-onset rule, silent trailing 'e' dropped), and
//! each note-on advances the syllable cursor: the syllable's vowel becomes
//! the formant target and its onset consonant fires a short articulation (a
//! plosive burst, a fricative hiss, a nasal murmur, a glide). Hyphenate a
//! word to override the split (`for-ty`). With no lyric set, vox is a
//! playable vowel instrument and the `vowel` knob (or a cable) is in charge.

use std::io;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::{
    event::{self, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseEventKind},
    execute,
    terminal::{enable_raw_mode, EnterAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Terminal,
};

use crate::routing::{self, SourceAddr};
use crate::shm::{AudioRingbuf, EventRingbuf, Manifest, ModulationBus, ShmTransport};
use crate::state;

// ── parameters ─────────────────────────────────────────────────────────────

/// The rows of the param list, top to bottom. A vertical list, so by the
/// axis rule j/k selects a row and h/l turns the knob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Param {
    /// Glottal pitch in Hz (a sequencer note replaces this while playing).
    Pitch,
    /// Vowel morph 0..1 across a → e → i → o → u.
    Vowel,
    /// Vocal-tract scale: shifts every formant together (size / "gender").
    Tract,
    /// Vibrato depth (a fixed ~5.5 Hz wobble; 0 = a dead-straight machine).
    Vibrato,
    /// Aspiration: vowel-colored breath noise mixed into the source.
    Breath,
    /// Output level.
    Level,
    /// Which sequencer track's notes this voice sings (a note-source bind).
    Notes,
}

/// Row order — also the undo-slot order for value rows.
const ROWS: [Param; 7] = [
    Param::Pitch,
    Param::Vowel,
    Param::Tract,
    Param::Vibrato,
    Param::Breath,
    Param::Level,
    Param::Notes,
];

/// Value rows that accept a modbus binding, in `srcs[]` index order. Notes
/// is bindable too but to a *note* source, handled separately.
const BINDABLE: [Param; 6] = [
    Param::Pitch,
    Param::Vowel,
    Param::Tract,
    Param::Vibrato,
    Param::Breath,
    Param::Level,
];

const PITCH_MIN: f32 = 55.0;
const PITCH_MAX: f32 = 880.0;
const TRACT_MIN: f32 = 0.6;
const TRACT_MAX: f32 = 1.6;

impl Param {
    fn label(self) -> &'static str {
        match self {
            Param::Pitch => "pitch",
            Param::Vowel => "vowel",
            Param::Tract => "tract",
            Param::Vibrato => "vibrato",
            Param::Breath => "breath",
            Param::Level => "level",
            Param::Notes => "notes",
        }
    }

    fn default_value(self) -> f32 {
        match self {
            Param::Pitch => 220.0,
            Param::Vowel => 0.0,
            Param::Tract => 1.0,
            Param::Vibrato => 0.3,
            Param::Breath => 0.15,
            Param::Level => 0.7,
            Param::Notes => 0.0,
        }
    }

    /// `srcs[]` index for a modbus-bindable value row, None otherwise.
    fn src_index(self) -> Option<usize> {
        BINDABLE.iter().position(|p| *p == self)
    }

    /// Map a raw modbus value (0..1 by convention) onto this row's range. A
    /// bound source REPLACES the manual value (los-wide convention): clamp
    /// then scale, predictably.
    fn map_mod(self, v: f32) -> f32 {
        let v = v.clamp(0.0, 1.0);
        match self {
            // exponential: equal CV steps are equal musical intervals
            Param::Pitch => PITCH_MIN * (PITCH_MAX / PITCH_MIN).powf(v),
            Param::Tract => TRACT_MIN + v * (TRACT_MAX - TRACT_MIN),
            Param::Vowel | Param::Vibrato | Param::Breath | Param::Level => v,
            // not modbus-bindable; exhaustive arm keeps the match honest
            Param::Notes => v,
        }
    }
}

// ── vowels & formants ────────────────────────────────────────────────────────
//
// Three resonant formants are enough for a clearly recognizable vowel. The
// tables below are conventional adult formant centers (Hz) and linear
// amplitudes; bandwidths are shared across vowels. Morphing interpolates
// between adjacent vowels, which is also how a /lyric/ glides syllable to
// syllable.

/// The five cardinal vowels the morph and the lyric engine speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vowel {
    A,
    E,
    I,
    O,
    U,
}

/// Morph order — `vowel` 0..1 walks this list.
const VOWELS: [Vowel; 5] = [Vowel::A, Vowel::E, Vowel::I, Vowel::O, Vowel::U];

/// Formant centers F1,F2,F3 (Hz) per vowel, in `VOWELS` order.
const FORMANT_HZ: [[f32; 3]; 5] = [
    [800.0, 1150.0, 2800.0], // a (father)
    [500.0, 1900.0, 2500.0], // e (bed)
    [320.0, 2300.0, 3000.0], // i (beet)
    [500.0, 900.0, 2450.0],  // o (boat)
    [320.0, 800.0, 2400.0],  // u (boot)
];

/// Linear amplitudes for F1,F2,F3 per vowel.
const FORMANT_AMP: [[f32; 3]; 5] = [
    [1.0, 0.45, 0.12],
    [1.0, 0.50, 0.20],
    [1.0, 0.40, 0.30],
    [1.0, 0.35, 0.10],
    [1.0, 0.25, 0.10],
];

/// Formant bandwidths (Hz), F1..F3 — shared across vowels.
const FORMANT_BW: [f32; 3] = [90.0, 110.0, 160.0];

/// A formant target: three (center Hz, linear amp) pairs.
#[derive(Debug, Clone, Copy)]
struct Formants {
    hz: [f32; 3],
    amp: [f32; 3],
}

impl Formants {
    /// The formant target for `vowel` 0..1, interpolating between the two
    /// bracketing cardinal vowels (linear in Hz — close enough across these
    /// spans, and monotonic, which is what the ear wants on a glide).
    fn morph(vowel: f32) -> Self {
        let p = vowel.clamp(0.0, 1.0) * (VOWELS.len() - 1) as f32;
        let i = (p.floor() as usize).min(VOWELS.len() - 2);
        let f = p - i as f32;
        let mut hz = [0.0; 3];
        let mut amp = [0.0; 3];
        for (k, (h, a)) in hz.iter_mut().zip(amp.iter_mut()).enumerate() {
            *h = FORMANT_HZ[i][k] + (FORMANT_HZ[i + 1][k] - FORMANT_HZ[i][k]) * f;
            *a = FORMANT_AMP[i][k] + (FORMANT_AMP[i + 1][k] - FORMANT_AMP[i][k]) * f;
        }
        Formants { hz, amp }
    }

    /// The cardinal formants for one vowel.
    #[cfg(test)]
    fn of(v: Vowel) -> Self {
        let i = VOWELS.iter().position(|x| *x == v).unwrap_or(0);
        Formants {
            hz: FORMANT_HZ[i],
            amp: FORMANT_AMP[i],
        }
    }

    /// The 0..1 morph position that lands on this vowel — so a lyric vowel
    /// can drive the same smoother the manual knob does.
    fn position(v: Vowel) -> f32 {
        let i = VOWELS.iter().position(|x| *x == v).unwrap_or(0);
        i as f32 / (VOWELS.len() - 1) as f32
    }
}

// ── consonants & the lyric engine ───────────────────────────────────────────
//
// A syllable is parsed into a leading consonant onset and a vowel. The
// onset is realized as a short articulation at note start; the vowel is the
// formant target the note settles on. This is a caricature of speech, not
// LPC — but it is enough to hear "happy birthday" in a melody.

/// How a syllable's leading consonant is articulated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Onset {
    /// Vowel-initial: straight in, no articulation.
    None,
    /// A stop: brief closure (silence/voice-bar) then a noise burst.
    Plosive { voiced: bool },
    /// Sustained turbulence (s/f/sh/h…) shaped by `cf` (Hz), fading in to
    /// the vowel; `voiced` adds the glottal buzz underneath (z/v).
    Fricative { voiced: bool, cf: f32 },
    /// A murmur (m/n): voiced, formants pulled low, then opening to vowel.
    Nasal,
    /// A glide (l/r/w/y): no noise, just a slower formant slide in.
    Glide,
}

/// One parsed syllable: the onset to articulate and the vowel to settle on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Syllable {
    pub onset: Onset,
    pub vowel: Vowel,
}

/// Classify a vowel letter to one of the five cardinals (y → i).
fn vowel_of(c: char) -> Option<Vowel> {
    match c.to_ascii_lowercase() {
        'a' => Some(Vowel::A),
        'e' => Some(Vowel::E),
        'i' | 'y' => Some(Vowel::I),
        'o' => Some(Vowel::O),
        'u' => Some(Vowel::U),
        _ => None,
    }
}

/// Parse the leading consonant cluster of a syllable into an onset.
/// Recognizes a few digraphs (th/sh/ch) before falling back per letter.
fn onset_of(cons: &str) -> Onset {
    let c = cons.to_ascii_lowercase();
    let two = c.get(0..2).unwrap_or("");
    match two {
        "sh" | "ch" => return Onset::Fricative { voiced: false, cf: 2500.0 },
        "th" => return Onset::Fricative { voiced: false, cf: 2000.0 },
        _ => {}
    }
    let Some(first) = c.chars().next() else {
        return Onset::None;
    };
    match first {
        'p' | 't' | 'k' | 'c' | 'q' => Onset::Plosive { voiced: false },
        'b' | 'd' | 'g' => Onset::Plosive { voiced: true },
        's' | 'x' => Onset::Fricative { voiced: false, cf: 6000.0 },
        'f' => Onset::Fricative { voiced: false, cf: 2200.0 },
        'h' => Onset::Fricative { voiced: false, cf: 1200.0 },
        'z' => Onset::Fricative { voiced: true, cf: 6000.0 },
        'v' => Onset::Fricative { voiced: true, cf: 2200.0 },
        'm' | 'n' => Onset::Nasal,
        'l' | 'r' | 'w' | 'j' | 'y' => Onset::Glide,
        _ => Onset::None,
    }
}

/// Parse one already-isolated syllable ("ha", "ppy", "birth") into onset +
/// vowel — the hyphen escape hatch, where the author has done the splitting.
/// The vowel is read as a spelling group (so "tu"→u, "dear"→ee); a token
/// with no vowel returns `None`.
fn parse_syllable(token: &str) -> Option<Syllable> {
    let split = token.find(|c| vowel_of(c).is_some())?;
    let (cons, rest) = token.split_at(split);
    let group: String = rest.chars().take_while(|c| vowel_of(*c).is_some()).collect();
    if group.is_empty() {
        return None;
    }
    Some(Syllable {
        onset: onset_of(cons),
        vowel: vowel_group_to_cardinal(&group),
    })
}

/// Is `c` one of the five plain vowel letters (no `y`)?
fn is_vowel_letter(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')
}

/// Map a vowel-group spelling ("ea", "oo", "ay", "o") to a cardinal vowel.
/// English orthography is a swamp; these are the common digraphs, checked
/// before falling back to the first vowel letter.
fn vowel_group_to_cardinal(g: &str) -> Vowel {
    if g.contains("oo") || g.contains("ou") || g.contains("ew") || g.contains("ue") || g.contains("ui") {
        Vowel::U
    } else if g.contains("ee") || g.contains("ea") || g.contains("ie") || g.contains("ey") {
        Vowel::I
    } else if g.contains("ai") || g.contains("ay") {
        Vowel::E // the /eɪ/ of "day"
    } else if g.contains("oa") || g.contains("oe") || g.contains("ow") {
        Vowel::O
    } else {
        g.chars().find_map(vowel_of).unwrap_or(Vowel::A)
    }
}

/// Split a plain-English word into sung syllables — one per vowel group,
/// consonants assigned by the maximal-onset rule (so "happy" → hap·py) and
/// a silent trailing 'e' dropped ("cake", "love"). A singing heuristic, not
/// a pronunciation dictionary: a hyphen in the lyric overrides it.
fn syllabify(word: &str) -> Vec<Syllable> {
    let w: Vec<char> = word
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let len = w.len();
    if len == 0 {
        return Vec::new();
    }
    // 'y' is a consonant glide when it opens a vowel (you, yes); else a vowel.
    let vowel_at = |i: usize| -> bool {
        let c = w[i];
        if is_vowel_letter(c) {
            return true;
        }
        if c == 'y' {
            let next_vowel = i + 1 < len && is_vowel_letter(w[i + 1]);
            let prev_vowel = i > 0 && is_vowel_letter(w[i - 1]);
            // a consonant glide only when it opens a vowel from a non-vowel
            return !next_vowel || prev_vowel;
        }
        false
    };
    // Vowel-group nuclei as [start, end) ranges.
    let mut nuclei: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < len {
        if vowel_at(i) {
            let start = i;
            while i < len && vowel_at(i) {
                i += 1;
            }
            nuclei.push((start, i));
        } else {
            i += 1;
        }
    }
    if nuclei.is_empty() {
        return Vec::new();
    }
    // Drop a silent final 'e' when another nucleus precedes it.
    if nuclei.len() > 1 {
        if let Some(&(s, e)) = nuclei.last() {
            if e == len && e - s == 1 && w[s] == 'e' {
                nuclei.pop();
            }
        }
    }
    let mut out = Vec::with_capacity(nuclei.len());
    let mut k = 0;
    while k < nuclei.len() {
        let (vs, ve) = nuclei[k];
        // Onset: leading consonants for the first nucleus, else the
        // consonant just before the vowel (keeping a trailing digraph).
        let onset: String = if k == 0 {
            w[..vs].iter().collect()
        } else {
            let cluster = &w[nuclei[k - 1].1..vs];
            match cluster.last() {
                None => String::new(),
                Some(&last) => {
                    let last2: String = cluster.iter().rev().take(2).rev().collect();
                    if matches!(last2.as_str(), "sh" | "ch" | "th" | "ph" | "wh") {
                        last2
                    } else {
                        last.to_string()
                    }
                }
            }
        };
        let group: String = w[vs..ve].iter().collect();
        out.push(Syllable {
            onset: onset_of(&onset),
            vowel: vowel_group_to_cardinal(&group),
        });
        k += 1;
    }
    out
}

/// Parse a lyric line into syllables. Words are separated by whitespace and
/// each is auto-syllabified, so plain English works ("happy birthday to
/// you"). A word written with hyphens is taken as the author's own split
/// ("ba-na-na", "for-ty"), bypassing the heuristic.
fn parse_lyric(line: &str) -> Vec<Syllable> {
    line.split_whitespace()
        .flat_map(|word| {
            if word.contains('-') {
                word.split('-')
                    .filter(|t| !t.is_empty())
                    .filter_map(parse_syllable)
                    .collect::<Vec<_>>()
            } else {
                syllabify(word)
            }
        })
        .collect()
}

/// Onset shaping at note start, as a function of how far through the onset
/// we are (`prog` 0→1). Returns `(voiced, noise, cf, droop)`:
/// - `voiced`: glottal-source gain,
/// - `noise`: turbulence/burst gain,
/// - `cf`: the noise's center frequency (Hz),
/// - `droop`: 0..1 pull of the formants toward a closed/low position
///   (the nasal murmur and the glide's slur).
fn onset_shape(onset: Onset, prog: f32) -> (f32, f32, f32, f32) {
    let p = prog.clamp(0.0, 1.0);
    match onset {
        Onset::None => (1.0, 0.0, 0.0, 0.0),
        Onset::Plosive { voiced } => {
            // closure for the first 60%, then a fast-decaying burst.
            if p < 0.6 {
                (if voiced { 0.25 } else { 0.0 }, 0.0, 0.0, if voiced { 0.4 } else { 1.0 })
            } else {
                let b = (1.0 - (p - 0.6) / 0.4).clamp(0.0, 1.0);
                (1.0 - b, b, 3500.0, 0.0)
            }
        }
        Onset::Fricative { voiced, cf } => {
            // turbulence fades out as the vowel comes up.
            let n = (1.0 - p).powf(0.5);
            (if voiced { p } else { p * p }, n, cf, 0.0)
        }
        Onset::Nasal => {
            // a low voiced murmur that opens into the vowel.
            (1.0, 0.0, 0.0, 1.0 - p)
        }
        Onset::Glide => {
            // no noise, just a slur: formants start low and rise.
            (1.0, 0.0, 0.0, (1.0 - p) * 0.7)
        }
    }
}

/// Onset duration in seconds for a class — how long the articulation runs
/// before the steady vowel.
fn onset_secs(onset: Onset) -> f32 {
    match onset {
        Onset::None => 0.0,
        Onset::Plosive { .. } => 0.07,
        Onset::Fricative { .. } => 0.09,
        Onset::Nasal => 0.06,
        Onset::Glide => 0.06,
    }
}

// ── shared state ───────────────────────────────────────────────────────────

/// Everything the UI edits and the audio thread reads. One mutex, two
/// threads, short critical sections.
struct VoxState {
    pitch: f32,
    vowel: f32,
    tract: f32,
    vibrato: f32,
    breath: f32,
    level: f32,
    /// The lyric line as typed (None = play as a vowel instrument).
    lyric: Option<String>,
    /// Parsed syllables of `lyric`, advanced one per note-on.
    syllables: Vec<Syllable>,
    /// Modbus bindings for the six value rows, by `BINDABLE` index.
    srcs: [Option<SourceAddr>; 6],
    /// Note-source binding (a `sequencer/N/tM` address), or None = all tracks.
    notes_src: Option<SourceAddr>,
    /// Live modbus channels for `srcs`, re-resolved periodically.
    resolved: [Option<usize>; 6],
    /// Effective values as the audio thread last used them (the UI "ghost").
    eff: [f32; 6],
    // ── audio-thread-published display fields ──
    /// Current note frequency (from a note, else the pitch knob).
    freq: f32,
    /// Gate open?
    gate: bool,
    /// Amp-envelope level, for the meter.
    env_now: f32,
    /// Index of the syllable currently being sung (into `syllables`).
    syl_cursor: usize,
    /// Cursor row (index into ROWS).
    selected: usize,
}

impl VoxState {
    fn new() -> Self {
        Self {
            pitch: Param::Pitch.default_value(),
            vowel: Param::Vowel.default_value(),
            tract: Param::Tract.default_value(),
            vibrato: Param::Vibrato.default_value(),
            breath: Param::Breath.default_value(),
            level: Param::Level.default_value(),
            lyric: None,
            syllables: Vec::new(),
            srcs: Default::default(),
            notes_src: None,
            resolved: Default::default(),
            eff: [
                Param::Pitch.default_value(),
                Param::Vowel.default_value(),
                Param::Tract.default_value(),
                Param::Vibrato.default_value(),
                Param::Breath.default_value(),
                Param::Level.default_value(),
            ],
            freq: Param::Pitch.default_value(),
            gate: false,
            env_now: 0.0,
            syl_cursor: 0,
            selected: 0,
        }
    }

    fn get(&self, p: Param) -> f32 {
        match p {
            Param::Pitch => self.pitch,
            Param::Vowel => self.vowel,
            Param::Tract => self.tract,
            Param::Vibrato => self.vibrato,
            Param::Breath => self.breath,
            Param::Level => self.level,
            // Notes has no scalar value; reset/0 clears its binding instead.
            Param::Notes => 0.0,
        }
    }

    fn set(&mut self, p: Param, v: f32) {
        match p {
            Param::Pitch => self.pitch = v.clamp(PITCH_MIN, PITCH_MAX),
            Param::Vowel => self.vowel = v.clamp(0.0, 1.0),
            Param::Tract => self.tract = v.clamp(TRACT_MIN, TRACT_MAX),
            Param::Vibrato => self.vibrato = v.clamp(0.0, 1.0),
            Param::Breath => self.breath = v.clamp(0.0, 1.0),
            Param::Level => self.level = v.clamp(0.0, 1.0),
            Param::Notes => {}
        }
    }

    /// The value the audio thread should use now: the live mod source when
    /// bound and resolvable, else the manual knob.
    fn effective(&self, p: Param, bus: Option<&ModulationBus>) -> f32 {
        match (p.src_index().and_then(|i| self.resolved[i]), bus) {
            (Some(ch), Some(bus)) => p.map_mod(bus.get(ch)),
            _ => self.get(p),
        }
    }

    fn current(&self) -> Param {
        ROWS[self.selected.min(ROWS.len() - 1)]
    }

    /// The binding for a row: value rows use `srcs`, the Notes row its own.
    fn row_src(&self, p: Param) -> Option<&Option<SourceAddr>> {
        match p {
            Param::Notes => Some(&self.notes_src),
            _ => p.src_index().map(|i| &self.srcs[i]),
        }
    }

    fn set_row_src(&mut self, p: Param, addr: Option<SourceAddr>) {
        match p {
            Param::Notes => self.notes_src = addr,
            _ => {
                if let Some(i) = p.src_index() {
                    self.srcs[i] = addr;
                    self.resolved[i] = None;
                }
            }
        }
    }

    /// Re-parse `lyric` into `syllables` and reset the cursor.
    fn refresh_syllables(&mut self) {
        self.syllables = self.lyric.as_deref().map(parse_lyric).unwrap_or_default();
        self.syl_cursor = 0;
    }
}

// ── undo ───────────────────────────────────────────────────────────────────
//
// Slots: 0..7 are the value of each ROWS entry (the Notes row has no scalar
// value, so its slot is inert); 10+i are the seven row bindings.

const SRC_SLOT_BASE: usize = 10;

impl crate::undo::ParamUndo for VoxState {
    fn get_param(&self, slot: usize) -> Option<crate::undo::ParamValue> {
        use crate::undo::ParamValue as V;
        if let Some(i) = slot.checked_sub(SRC_SLOT_BASE) {
            let p = *ROWS.get(i)?;
            let src = self.row_src(p)?;
            return Some(V::Src(src.as_ref().map(|a| a.to_string())));
        }
        let p = *ROWS.get(slot)?;
        Some(V::F32(self.get(p)))
    }

    fn set_param(&mut self, slot: usize, value: crate::undo::ParamValue) {
        use crate::undo::ParamValue as V;
        if let Some(i) = slot.checked_sub(SRC_SLOT_BASE) {
            if let (Some(&p), V::Src(v)) = (ROWS.get(i), value) {
                self.set_row_src(p, v.as_deref().and_then(SourceAddr::parse));
            }
            return;
        }
        if let (Some(&p), V::F32(v)) = (ROWS.get(slot), value) {
            self.set(p, v);
        }
    }
}

// ── persistence ────────────────────────────────────────────────────────────

fn snapshot_params(s: &VoxState) -> state::VoxParams {
    let src = |i: usize| s.srcs[i].as_ref().map(|a| a.to_string());
    state::VoxParams {
        format: state::STATE_FORMAT,
        pitch: Some(s.pitch),
        vowel: Some(s.vowel),
        tract: Some(s.tract),
        vibrato: Some(s.vibrato),
        breath: Some(s.breath),
        level: Some(s.level),
        lyric: s.lyric.clone(),
        pitch_src: src(0),
        vowel_src: src(1),
        tract_src: src(2),
        vibrato_src: src(3),
        breath_src: src(4),
        level_src: src(5),
        notes_src: s.notes_src.as_ref().map(|a| a.to_string()),
    }
}

fn apply_params(s: &mut VoxState, p: &state::VoxParams) {
    if let Some(v) = p.pitch {
        s.set(Param::Pitch, v);
    }
    if let Some(v) = p.vowel {
        s.set(Param::Vowel, v);
    }
    if let Some(v) = p.tract {
        s.set(Param::Tract, v);
    }
    if let Some(v) = p.vibrato {
        s.set(Param::Vibrato, v);
    }
    if let Some(v) = p.breath {
        s.set(Param::Breath, v);
    }
    if let Some(v) = p.level {
        s.set(Param::Level, v);
    }
    if p.lyric.is_some() {
        s.lyric = p.lyric.clone().filter(|l| !l.trim().is_empty());
        s.refresh_syllables();
    }
    let parse = |o: &Option<String>| o.as_deref().and_then(SourceAddr::parse);
    s.srcs = [
        parse(&p.pitch_src),
        parse(&p.vowel_src),
        parse(&p.tract_src),
        parse(&p.vibrato_src),
        parse(&p.breath_src),
        parse(&p.level_src),
    ];
    s.notes_src = parse(&p.notes_src);
    s.resolved = Default::default();
}

// ── the DSP core ─────────────────────────────────────────────────────────────

/// A 2-pole resonant band-pass (one formant), as a transposed biquad. Recomputed
/// each block from a center frequency and bandwidth — cheap at block rate.
#[derive(Default, Clone, Copy)]
struct Biquad {
    b0: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    /// Unity-peak band-pass (RBJ cookbook, constant 0 dB peak gain): the
    /// passband peaks at ~1.0 regardless of Q, so per-formant loudness is set
    /// purely by `FORMANT_AMP`.
    fn set_bandpass(&mut self, cf: f32, bw: f32, sr: f32) {
        let cf = cf.clamp(20.0, sr * 0.45);
        let w0 = std::f32::consts::TAU * cf / sr;
        let (sin, cos) = w0.sin_cos();
        let q = (cf / bw.max(1.0)).clamp(0.5, 40.0);
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = alpha / a0;
        self.b2 = -alpha / a0;
        self.a1 = -2.0 * cos / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        // Transposed direct form II (b1 = 0 for this band-pass). Stable across
        // the block-rate coefficient updates; the carried state is small.
        let y = self.b0 * x + self.z1;
        self.z1 = -self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// A tiny, fast, allocation-free white-noise source (xorshift → ±1).
struct Noise(u32);
impl Noise {
    fn new() -> Self {
        Noise(0x1234_5678)
    }
    #[inline]
    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

/// All the per-sample DSP state the audio thread carries across blocks.
struct Engine {
    phase: f32,       // glottal saw phase 0..1
    vib_phase: f32,   // vibrato LFO phase 0..1
    env: f32,         // amp envelope 0..1
    vowel_pos: f32,   // smoothed vowel-morph position
    formants: [Biquad; 3],
    noise: Noise,
    noise_bp: Biquad, // shapes turbulence to the onset center frequency
    onset: Onset,     // current note's articulation
    onset_t: f32,     // seconds elapsed in the onset
    gate_prev: bool,
}

impl Engine {
    fn new() -> Self {
        Engine {
            phase: 0.0,
            vib_phase: 0.0,
            env: 0.0,
            vowel_pos: 0.0,
            formants: [Biquad::default(); 3],
            noise: Noise::new(),
            noise_bp: Biquad::default(),
            onset: Onset::None,
            onset_t: 0.0,
            gate_prev: false,
        }
    }
}

/// Vibrato rate (Hz) — a natural singer's wobble.
const VIB_HZ: f32 = 5.5;

// ── the audio thread ───────────────────────────────────────────────────────

const FALLBACK_RATE: f32 = 48_000.0;

fn audio_thread(state: Arc<Mutex<VoxState>>, instance: usize) -> Result<()> {
    let shm_name = format!("/los_audio_vox_{}", instance);
    let mut ringbuf = AudioRingbuf::create(&shm_name).context("creating SHM audio ringbuffer")?;

    let mut manifest = Manifest::open().or_else(|_| Manifest::create())?;
    manifest.register("vox", instance, Some(&shm_name), 1)?;
    let mod_base = manifest.claimed_base();

    let mut modbus = ModulationBus::open()
        .or_else(|_| ModulationBus::create())
        .ok();
    let mut events = EventRingbuf::open_dynamic().ok();

    let channels = ringbuf.channels() as usize;
    let slot_frames = ringbuf.slot_frames() as usize;
    let mut block = vec![0.0_f32; ringbuf.slot_len()];

    let mut transport = ShmTransport::open().ok();
    let rate_of = |t: &Option<ShmTransport>| {
        t.as_ref()
            .map(|t| t.sample_rate() as f32)
            .filter(|r| *r > 0.0)
            .unwrap_or(FALLBACK_RATE)
    };
    let mut sample_rate = rate_of(&transport);
    let mut slot_duration =
        Duration::from_nanos((slot_frames as f64 / sample_rate as f64 * 1e9) as u64);

    let mut eng = Engine::new();
    let mut note_filter: Option<u8> = None;
    let mut blocks: u64 = 0;

    loop {
        let tick = Instant::now();

        if events.is_none() {
            events = EventRingbuf::open_dynamic().ok();
        }
        if modbus.is_none() {
            modbus = ModulationBus::open().or_else(|_| ModulationBus::create()).ok();
        }

        // Slow path (~170 ms): pick up the device rate, re-resolve bindings,
        // and publish what we listen to.
        if blocks.is_multiple_of(128) {
            if transport.is_none() {
                transport = ShmTransport::open().ok();
            }
            let now_rate = rate_of(&transport);
            if (now_rate - sample_rate).abs() > 0.5 {
                sample_rate = now_rate;
                slot_duration =
                    Duration::from_nanos((slot_frames as f64 / sample_rate as f64 * 1e9) as u64);
            }
            let entries = manifest.entries();
            let mut s = state.lock().unwrap();
            for i in 0..s.srcs.len() {
                s.resolved[i] = s.srcs[i].as_ref().and_then(|a| routing::resolve(&entries, a));
            }
            note_filter = s.notes_src.as_ref().and_then(routing::note_source_track);
            let chan_mask = s
                .resolved
                .iter()
                .flatten()
                .filter(|&&c| c < 64)
                .fold(0u64, |m, &c| m | (1 << c));
            let note_mask = note_filter.filter(|&t| t < 8).map_or(0u8, |t| 1 << t);
            drop(s);
            manifest.publish_consumes(chan_mask, note_mask);
        }

        // Drain note events. A note-on sets pitch + opens the gate and (with
        // a lyric) advances the syllable cursor; a note-off closes the gate.
        if let Some(ref mut ev) = events {
            while let Some(event) = ev.read_event() {
                if let Some(t) = note_filter {
                    if event.source != t {
                        continue;
                    }
                }
                let mut s = state.lock().unwrap();
                match event.event_type {
                    0 => {
                        s.freq = event.value;
                        s.gate = true;
                    }
                    1 => s.gate = false,
                    _ => {}
                }
            }
        }

        // Snapshot params + the note state under one short lock.
        let (pitch, vowel_knob, tract, vibrato, breath, level, freq, gate, lyric_syl) = {
            let mut s = state.lock().unwrap();
            let bus = modbus.as_ref();
            let snap = (
                s.effective(Param::Pitch, bus),
                s.effective(Param::Vowel, bus),
                s.effective(Param::Tract, bus),
                s.effective(Param::Vibrato, bus),
                s.effective(Param::Breath, bus),
                s.effective(Param::Level, bus),
                s.freq,
                s.gate,
                // the syllable to articulate on a fresh note-on
                s.syllables.get(s.syl_cursor).copied(),
            );
            s.eff = [snap.0, snap.1, snap.2, snap.3, snap.4, snap.5];
            snap
        };

        // The carrier pitch: a live note overrides the knob; with no note
        // and no gate yet, fall back to the knob so the UI demo is audible.
        let base_freq = if gate || freq > 0.0 { freq } else { pitch };

        // Note-on edge: retrigger the envelope, set the onset articulation,
        // and (with a lyric) advance the cursor for next time.
        if gate && !eng.gate_prev {
            let (onset, vowel_target) = match lyric_syl {
                Some(syl) => (syl.onset, Formants::position(syl.vowel)),
                None => (Onset::None, vowel_knob),
            };
            eng.onset = onset;
            eng.onset_t = 0.0;
            // jump partway so the glide still audibly slides in
            eng.vowel_pos = eng.vowel_pos * 0.4 + vowel_target * 0.6;
            if lyric_syl.is_some() {
                let mut s = state.lock().unwrap();
                if !s.syllables.is_empty() {
                    s.syl_cursor = (s.syl_cursor + 1) % s.syllables.len();
                }
            }
        }
        eng.gate_prev = gate;

        // The vowel target the note is settling toward.
        let vowel_target = match lyric_syl {
            Some(syl) => Formants::position(syl.vowel),
            None => vowel_knob,
        };

        // Envelope timing (per-sample increments). Soft attack, long release
        // so a note sung over the following rest rings on like a held breath.
        let atk = 1.0 / (0.025 * sample_rate); // ~25 ms
        let rel = 1.0 / (0.32 * sample_rate); // ~320 ms
        let vowel_glide = 1.0 / (0.05 * sample_rate); // ~50 ms formant slide
        let vib_inc = VIB_HZ / sample_rate;

        for frame in 0..slot_frames {
            // amp envelope (linear AR; sustains at 1 while gated)
            if gate {
                eng.env = (eng.env + atk).min(1.0);
            } else {
                eng.env = (eng.env - rel).max(0.0);
            }

            // vowel morph glides toward the target
            eng.vowel_pos += (vowel_target - eng.vowel_pos).clamp(-vowel_glide, vowel_glide);

            // onset shaping
            let dur = onset_secs(eng.onset).max(1e-4);
            let prog = (eng.onset_t / dur).min(1.0);
            let (voiced_g, noise_g, noise_cf, droop) = onset_shape(eng.onset, prog);
            eng.onset_t += 1.0 / sample_rate;

            // vibrato → pitch
            let vib = (eng.vib_phase * std::f32::consts::TAU).sin();
            let freq = base_freq * (1.0 + vibrato * 0.04 * vib);

            // glottal source: a sawtooth, softened, plus aspiration noise.
            let saw = 2.0 * eng.phase - 1.0;
            let asp = eng.noise.next() * (breath * 0.5 + 0.02);
            let source = (saw * voiced_g + asp) * eng.env;

            // formant bank: droop pulls centers down toward a closed tract.
            let target = Formants::morph(eng.vowel_pos);
            let mut voiced_out = 0.0;
            for (k, bq) in eng.formants.iter_mut().enumerate() {
                let cf = target.hz[k] * tract * (1.0 - 0.55 * droop);
                bq.set_bandpass(cf, FORMANT_BW[k], sample_rate);
                voiced_out += bq.process(source) * target.amp[k];
            }

            // turbulence/burst for fricatives & plosives, band-passed to cf.
            let mut noise_out = 0.0;
            if noise_g > 0.0 {
                eng.noise_bp.set_bandpass(noise_cf.max(200.0), noise_cf.max(200.0) * 0.6, sample_rate);
                noise_out = eng.noise_bp.process(eng.noise.next()) * noise_g * eng.env;
            }

            // soft-limit: a sustained formant-centred tone can ring past ±1
            // at unity band-pass gain, so tame peaks before the mixer.
            let sample = ((voiced_out * 0.9 + noise_out * 0.5) * level).clamp(-1.0, 1.0);
            for ch in 0..channels {
                block[frame * channels + ch] = sample;
            }

            eng.phase = (eng.phase + freq / sample_rate).fract();
            eng.vib_phase = (eng.vib_phase + vib_inc).fract();
        }

        // Publish the amp envelope as our mod output, and mirror display state.
        if let (Some(base), Some(bus)) = (mod_base, modbus.as_mut()) {
            bus.set(base, eng.env);
        }
        if let Ok(mut s) = state.lock() {
            s.env_now = eng.env;
            s.freq = base_freq;
        }

        while ringbuf.write(&block).is_err() {
            thread::sleep(Duration::from_micros(500));
        }

        blocks += 1;
        let elapsed = tick.elapsed();
        if elapsed < slot_duration {
            thread::sleep(slot_duration - elapsed);
        }
    }
}

// ── rendering ──────────────────────────────────────────────────────────────

/// Normalized 0..1 position for a value, for drawing its bar.
fn norm(p: Param, v: f32) -> f32 {
    match p {
        Param::Pitch => (v / PITCH_MIN).log2() / (PITCH_MAX / PITCH_MIN).log2(),
        Param::Tract => (v - TRACT_MIN) / (TRACT_MAX - TRACT_MIN),
        Param::Vowel | Param::Vibrato | Param::Breath | Param::Level => v,
        Param::Notes => 0.0,
    }
}

/// The vowel label nearest a morph position, for the readout ("vowel a→e").
fn vowel_name(pos: f32) -> &'static str {
    let i = (pos.clamp(0.0, 1.0) * (VOWELS.len() - 1) as f32).round() as usize;
    ["a", "e", "i", "o", "u"][i.min(4)]
}

/// Value text for a row.
fn param_text(p: Param, v: f32) -> String {
    match p {
        Param::Pitch => format!("{:.0} Hz", v),
        Param::Vowel => format!("{} ({:.0}%)", vowel_name(v), v * 100.0),
        Param::Tract => format!("{:.2}×", v),
        Param::Vibrato | Param::Breath | Param::Level => format!("{:.0}%", v * 100.0),
        Param::Notes => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_ui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    s: &VoxState,
    instance: usize,
    show_help: bool,
    overlay: Option<&str>,
    picker: Option<(Vec<String>, usize)>,
    entries: &[crate::shm::ManifestEntry],
) -> Result<()> {
    use crate::theme;

    terminal.draw(|f| {
        let area = f.area();
        let w = area.width as usize;
        let h = area.height as usize;
        let mut lines: Vec<Line> = Vec::new();

        lines.push(theme::header("VOX", &format!("sing {}", instance), "", w));

        // A live envelope meter + the note/vowel readout.
        let m = s.env_now;
        lines.push(Line::from(vec![
            Span::styled("  env ".to_string(), theme::chrome()),
            Span::styled(theme::meter_char(m).to_string(), theme::signal(theme::cv_ramp(m))),
            Span::styled(
                format!(
                    " {:>4.0}Hz {} {}",
                    s.freq,
                    if s.gate { "▶" } else { "·" },
                    vowel_name(s.vowel),
                ),
                theme::dim(),
            ),
        ]));
        lines.push(Line::from(""));

        let bar_w = theme::bar_width(w, 28);
        for (row, p) in ROWS.iter().enumerate() {
            let selected = row == s.selected;
            let bound = s.row_src(*p).is_some_and(|b| b.is_some());
            let shown = match p.src_index() {
                Some(i) if bound => s.eff[i],
                _ => s.get(*p),
            };
            let label_style = if selected {
                theme::selected()
            } else {
                theme::chrome()
            };
            let mut spans: Vec<Span> =
                vec![Span::styled(format!(" {:<7}", p.label()), label_style)];
            let hue = s
                .row_src(*p)
                .and_then(|b| b.as_ref())
                .map(|a| routing::cable_color(entries, a));
            if *p == Param::Notes {
                // The Notes row shows its bound track, not a bar.
                let txt = match &s.notes_src {
                    Some(a) => format!("◂ {}", a),
                    None => "all tracks".to_string(),
                };
                let st = if selected {
                    theme::selected()
                } else {
                    hue.map(theme::signal).unwrap_or_else(theme::dim)
                };
                spans.push(Span::styled(format!(" {}", txt), st));
            } else {
                spans.extend(theme::bar(
                    norm(*p, shown),
                    None,
                    bar_w,
                    hue.unwrap_or_else(theme::cv),
                ));
                let vstyle = if selected {
                    theme::selected()
                } else if let Some(hue) = hue {
                    theme::signal(hue)
                } else {
                    theme::value()
                };
                let mark = if bound { theme::BIND } else { ' ' };
                spans.push(Span::styled(format!(" {}{}", mark, param_text(*p, shown)), vstyle));
                if let Some(addr) = s.row_src(*p).and_then(|b| b.as_ref()) {
                    spans.push(Span::styled(format!("  ◂ {}", addr), theme::dim()));
                }
            }
            lines.push(Line::from(spans));
        }

        // The lyric line, with the current syllable marked.
        lines.push(Line::from(""));
        match &s.lyric {
            Some(_) if !s.syllables.is_empty() => {
                let syls: Vec<String> = s
                    .syllables
                    .iter()
                    .map(|sy| format!("{}{}", onset_glyph(sy.onset), vowel_glyph(sy.vowel)))
                    .collect();
                let mut spans = vec![Span::styled("  ♪ ".to_string(), theme::chrome())];
                for (i, syl) in syls.iter().enumerate() {
                    let st = if i == s.syl_cursor {
                        theme::selected()
                    } else {
                        theme::dim()
                    };
                    spans.push(Span::styled(format!("{} ", syl), st));
                }
                lines.push(Line::from(spans));
            }
            _ => lines.push(Line::from(Span::styled(
                "  ♪ (no lyric — :set lyric happy birthday to you)".to_string(),
                theme::dim(),
            ))),
        }

        theme::anchor_bottom(&mut lines, h, 2);
        lines.push(theme::rule(w));
        lines.push(theme::status("NORMAL", overlay.unwrap_or(""), "", w));
        f.render_widget(Paragraph::new(lines), area);

        if show_help {
            let help = Paragraph::new(vec![
                Line::from("━━━ VOX · a formant singing voice ━━━"),
                Line::from(""),
                Line::from("  j/k        Select param (counts, wraps)"),
                Line::from("  h/l        Adjust (H/L coarse, counts)"),
                Line::from("  0          Reset param / clear a binding"),
                Line::from("  @          Bind a source · x unbinds"),
                Line::from("  :set lyric happy birthday to you"),
                Line::from("  u / ^r     Undo / redo · ^s save"),
                Line::from("  :w/:e/:q   Patches / quit · Space transport"),
                Line::from(""),
                Line::from("Bind `notes` to a sequencer track to sing a"),
                Line::from("melody; set a lyric and each note takes the"),
                Line::from("next syllable. Source: modules/vox.rs."),
                Line::from(""),
                Line::from("  ? closes help"),
            ])
            .style(Style::default().fg(theme::ink()).bg(theme::bg()))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme::chrome())
                    .title(Span::styled(" VOX ", theme::chrome_hi())),
            );
            f.render_widget(help, area);
        }

        if let Some((rows, sel)) = picker {
            let ph = (rows.len() as u16 + 2).min(area.height);
            let pw = rows.iter().map(|r| r.len()).max().unwrap_or(10).max(20) as u16 + 4;
            let r = ratatui::layout::Rect::new(
                (area.width.saturating_sub(pw)) / 2,
                (area.height.saturating_sub(ph)) / 2,
                pw.min(area.width),
                ph,
            );
            f.render_widget(ratatui::widgets::Clear, r);
            let items: Vec<ratatui::widgets::ListItem> = rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let style = if i == sel {
                        theme::selected()
                    } else {
                        theme::value()
                    };
                    ratatui::widgets::ListItem::new(row.clone()).style(style)
                })
                .collect();
            let list = ratatui::widgets::List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme::chrome())
                    .title(Span::styled(" bind source ", theme::chrome_hi())),
            );
            f.render_widget(list, r);
        }
    })?;
    Ok(())
}

/// A one-char glyph for an onset, for the lyric readout.
fn onset_glyph(o: Onset) -> &'static str {
    match o {
        Onset::None => "",
        Onset::Plosive { .. } => "·",
        Onset::Fricative { .. } => "ʃ",
        Onset::Nasal => "n",
        Onset::Glide => "ʎ",
    }
}

fn vowel_glyph(v: Vowel) -> &'static str {
    match v {
        Vowel::A => "a",
        Vowel::E => "e",
        Vowel::I => "i",
        Vowel::O => "o",
        Vowel::U => "u",
    }
}

// ── editing helpers ────────────────────────────────────────────────────────

fn adjust_param(s: &mut VoxState, steps: i32, coarse: bool) {
    use crate::keys::step_f32;
    let p = s.current();
    let v = s.get(p);
    let new = match p {
        Param::Pitch => step_f32(v, steps, 1.0, coarse, PITCH_MIN, PITCH_MAX),
        Param::Tract => step_f32(v, steps, 0.02, coarse, TRACT_MIN, TRACT_MAX),
        Param::Vowel | Param::Vibrato | Param::Breath | Param::Level => {
            step_f32(v, steps, 0.05, coarse, 0.0, 1.0)
        }
        // Notes is adjusted via @ / x, not h/l.
        Param::Notes => v,
    };
    s.set(p, new);
}

// ── entry point ────────────────────────────────────────────────────────────

pub fn run(instance: usize) -> Result<()> {
    state::setup_save_signal();
    state::setup_reload_signal();
    state::write_pid_file("vox", instance);

    let shared = Arc::new(Mutex::new(VoxState::new()));

    if let Ok(p) = state::load_module_state::<state::VoxParams>("vox", instance) {
        apply_params(&mut shared.lock().unwrap(), &p);
    }

    let audio_state = Arc::clone(&shared);
    let audio_builder =
        thread::Builder::new().name(String::from("vox-audio")).stack_size(4 * 1024 * 1024);
    let _ = audio_builder.spawn(move || {
        if let Err(e) = audio_thread(audio_state, instance) {
            eprintln!("[vox {}] audio thread error: {}", instance, e);
        }
    });

    for attempt in 0..20 {
        match enable_raw_mode() {
            Ok(()) => break,
            Err(e) if attempt < 19 => {
                let _ = e;
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(anyhow::anyhow!("enabling raw mode: {}", e)),
        }
    }
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let mut show_help = false;
    let mut count = crate::keys::Count::default();
    let mut pending_g = false;
    let mut history = crate::undo::ParamHistory::default();
    let mut ex = crate::excmd::ExLine::default();
    let mut picker = crate::picker::Picker::default();
    let mut ex_msg: Option<String> = None;
    let mut patch_name: Option<String> = None;
    let mut should_quit = false;
    let mut transport_ui: Option<ShmTransport> = ShmTransport::open().ok();
    let manifest = Manifest::open().or_else(|_| Manifest::create())?;
    let mut ui_entries: Vec<crate::shm::ManifestEntry> = Vec::new();
    let mut ui_entries_at: Option<Instant> = None;
    let mut baseline =
        state::to_toml_string(&snapshot_params(&shared.lock().unwrap())).unwrap_or_default();

    loop {
        if state::check_save_signal() {
            let params = snapshot_params(&shared.lock().unwrap());
            let _ = state::save_module_state("vox", instance, &params);
        }
        if state::check_reload_signal() {
            if let Ok(p) = state::load_module_state::<state::VoxParams>("vox", instance) {
                apply_params(&mut shared.lock().unwrap(), &p);
            }
        }

        if ui_entries_at.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            ui_entries = manifest.entries();
            ui_entries_at = Some(Instant::now());
        }

        let overlay = if ex.is_active() {
            Some(ex.display())
        } else {
            ex_msg.clone()
        };
        {
            let s = shared.lock().unwrap();
            let picker_rows = picker.is_active().then(|| picker.rows());
            draw_ui(
                &mut terminal,
                &s,
                instance,
                show_help,
                overlay.as_deref(),
                picker_rows,
                &ui_entries,
            )?;
        }

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let ev = event::read()?;

        if let Event::Mouse(m) = ev {
            if picker.is_active() || ex.is_active() {
                continue;
            }
            match m.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let steps = if m.kind == MouseEventKind::ScrollUp { 1 } else { -1 };
                    use crate::undo::ParamUndo;
                    let mut s = shared.lock().unwrap();
                    let slot = s.selected;
                    let old = s.get_param(slot);
                    adjust_param(&mut s, steps, false);
                    let new = s.get_param(slot);
                    if let (Some(old), Some(new)) = (old, new) {
                        history.record(slot, "Adjust", old, new);
                    }
                }
                MouseEventKind::Down(_) => {
                    let row = (m.row as usize).saturating_sub(3);
                    if row < ROWS.len() {
                        shared.lock().unwrap().selected = row;
                    }
                }
                _ => {}
            }
            continue;
        }
        let Event::Key(key) = ev else { continue };
        ex_msg = None;

        if picker.is_active() {
            if let crate::picker::PickerEvent::Chosen(addr) = picker.handle_key(key.code) {
                use crate::undo::{ParamUndo, ParamValue};
                let mut s = shared.lock().unwrap();
                let p = s.current();
                if let Some(slot_i) = ROWS.iter().position(|r| *r == p) {
                    let slot = SRC_SLOT_BASE + slot_i;
                    let old = s.get_param(slot);
                    s.set_row_src(p, addr.clone());
                    if let Some(old) = old {
                        history.record(slot, "Bind", old, ParamValue::Src(addr.map(|a| a.to_string())));
                    }
                }
            }
            continue;
        }
        if ex.is_active() {
            let completer =
                crate::excmd::standard_completer(crate::excmd::patch_names(&state::patches_dir()));
            if let crate::excmd::ExEvent::Submit(cmd) = ex.handle_key(key.code, &completer) {
                use crate::excmd::ExCommand;
                let params = snapshot_params(&shared.lock().unwrap());
                match cmd {
                    ExCommand::Write(name) => {
                        ex_msg = Some(
                            match crate::excmd::ex_write(name, &mut patch_name, &mut baseline, &params) {
                                Ok(m) | Err(m) => m,
                            },
                        );
                    }
                    ExCommand::Edit(name) => match state::load_patch::<state::VoxParams>(&name) {
                        Ok(p) => {
                            apply_params(&mut shared.lock().unwrap(), &p);
                            baseline =
                                state::to_toml_string(&snapshot_params(&shared.lock().unwrap()))
                                    .unwrap_or_default();
                            patch_name = Some(name.clone());
                            ex_msg = Some(format!("Loaded {}", name));
                        }
                        Err(e) => ex_msg = Some(e.to_string()),
                    },
                    ExCommand::Quit { force } => {
                        if !force && crate::excmd::is_dirty(&params, &baseline) {
                            ex_msg = Some(String::from(
                                "Unsaved changes (:q! to discard, :w <name> to save)",
                            ));
                        } else {
                            should_quit = true;
                        }
                    }
                    ExCommand::WriteQuit(name) => {
                        match crate::excmd::ex_write(name, &mut patch_name, &mut baseline, &params) {
                            Ok(_) => should_quit = true,
                            Err(m) => ex_msg = Some(m),
                        }
                    }
                    ExCommand::Set(k, v) => {
                        let mut s = shared.lock().unwrap();
                        ex_msg = Some(ex_set(&mut s, &mut history, &k, &v));
                    }
                    ExCommand::Unknown(c) => ex_msg = Some(format!("Not a command: {}", c)),
                }
            }
            if should_quit {
                break;
            }
            continue;
        }

        if !matches!(key.code, KeyCode::Char('g')) {
            pending_g = false;
        }
        if key.code == KeyCode::Char('r') && key.modifiers == KeyModifiers::CONTROL {
            let n = count.take();
            let mut s = shared.lock().unwrap();
            ex_msg = Some(crate::undo::history_status("Redo", n, || history.redo(&mut *s)));
            continue;
        }
        if key.code == KeyCode::Char('s') && key.modifiers == KeyModifiers::CONTROL {
            let params = snapshot_params(&shared.lock().unwrap());
            let _ = state::save_module_state("vox", instance, &params);
            ex_msg = Some(String::from("Saved"));
            continue;
        }

        match key.code {
            KeyCode::Char(c) if c.is_ascii_digit() && count.push(c) => {}
            KeyCode::Char('j') | KeyCode::Down => {
                let n = count.take() as i32;
                let mut s = shared.lock().unwrap();
                s.selected = crate::keys::cycle(s.selected, n, ROWS.len());
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let n = count.take() as i32;
                let mut s = shared.lock().unwrap();
                s.selected = crate::keys::cycle(s.selected, -n, ROWS.len());
            }
            KeyCode::Char(c @ ('h' | 'l' | 'H' | 'L')) => {
                let n = count.take() as i32;
                let (steps, coarse) = match c {
                    'h' => (-n, false),
                    'l' => (n, false),
                    'H' => (-n, true),
                    _ => (n, true),
                };
                use crate::undo::ParamUndo;
                let mut s = shared.lock().unwrap();
                let slot = s.selected;
                let old = s.get_param(slot);
                adjust_param(&mut s, steps, coarse);
                let new = s.get_param(slot);
                if let (Some(old), Some(new)) = (old, new) {
                    history.record(slot, "Adjust", old, new);
                }
            }
            KeyCode::Char('0') => {
                count.clear();
                use crate::undo::{ParamUndo, ParamValue};
                let mut s = shared.lock().unwrap();
                let p = s.current();
                let slot = s.selected;
                let old = s.get_param(slot);
                if p == Param::Notes {
                    // reset on the notes row clears its binding
                    let bslot = SRC_SLOT_BASE + slot;
                    let bold = s.get_param(bslot);
                    s.set_row_src(Param::Notes, None);
                    if let Some(bold) = bold {
                        history.record(bslot, "Unbind", bold, ParamValue::Src(None));
                    }
                } else {
                    s.set(p, p.default_value());
                    if let Some(old) = old {
                        let new = s.get_param(slot).unwrap_or(ParamValue::F32(p.default_value()));
                        history.record(slot, "Reset", old, new);
                    }
                }
            }
            KeyCode::Char('@') => {
                count.clear();
                let s = shared.lock().unwrap();
                let p = s.current();
                let current = s.row_src(p).and_then(|b| b.clone());
                drop(s);
                let sources = Manifest::open()
                    .map(|m| routing::live_sources(&m.entries()))
                    .unwrap_or_default();
                picker.open(sources, current.as_ref());
            }
            KeyCode::Char('x') => {
                count.clear();
                use crate::undo::{ParamUndo, ParamValue};
                let mut s = shared.lock().unwrap();
                let p = s.current();
                if s.row_src(p).is_some_and(|b| b.is_some()) {
                    if let Some(slot_i) = ROWS.iter().position(|r| *r == p) {
                        let slot = SRC_SLOT_BASE + slot_i;
                        let old = s.get_param(slot);
                        s.set_row_src(p, None);
                        if let Some(old) = old {
                            history.record(slot, "Unbind", old, ParamValue::Src(None));
                        }
                    }
                }
            }
            KeyCode::Char('u') => {
                let n = count.take();
                let mut s = shared.lock().unwrap();
                ex_msg = Some(crate::undo::history_status("Undo", n, || history.undo(&mut *s)));
            }
            KeyCode::Char('g') => {
                count.clear();
                if pending_g {
                    pending_g = false;
                    shared.lock().unwrap().selected = 0;
                } else {
                    pending_g = true;
                }
            }
            KeyCode::Char('G') => {
                count.clear();
                shared.lock().unwrap().selected = ROWS.len() - 1;
            }
            KeyCode::Char(' ') => {
                if transport_ui.is_none() {
                    transport_ui = ShmTransport::open().ok();
                }
                if let Some(ref mut t) = transport_ui {
                    t.toggle_playing();
                }
            }
            KeyCode::Char(':') => {
                count.clear();
                ex.open();
            }
            KeyCode::Char('?') => {
                count.clear();
                show_help = !show_help;
            }
            _ => {
                count.clear();
            }
        }
        if should_quit {
            break;
        }
    }

    crossterm::terminal::disable_raw_mode()?;
    execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen)?;
    Ok(())
}

/// `:set <key> <value>` — every value row by label, plus `lyric <line>`.
fn ex_set(
    s: &mut VoxState,
    history: &mut crate::undo::ParamHistory,
    key: &str,
    value: &str,
) -> String {
    use crate::undo::ParamUndo;
    if key == "lyric" {
        let line = value.trim();
        s.lyric = if line.is_empty() {
            None
        } else {
            Some(line.to_string())
        };
        s.refresh_syllables();
        return match &s.lyric {
            Some(_) => format!("lyric: {} syllables", s.syllables.len()),
            None => String::from("lyric cleared"),
        };
    }
    let Some(p) = ROWS
        .iter()
        .find(|p| p.label() == key && **p != Param::Notes)
        .copied()
    else {
        return format!(
            "Unknown setting: {} (pitch vowel tract vibrato breath level lyric)",
            key
        );
    };
    match value.parse::<f32>() {
        Ok(v) => {
            let slot = ROWS.iter().position(|r| *r == p).unwrap_or(0);
            let old = s.get_param(slot);
            s.set(p, v);
            let new = s.get_param(slot);
            if let (Some(old), Some(new)) = (old, new) {
                history.record(slot, "Set", old, new);
            }
            format!("{} = {}", p.label(), param_text(p, s.get(p)))
        }
        Err(_) => format!("{}: not a number: {}", key, value),
    }
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjust_respects_ranges_and_steps() {
        let mut s = VoxState::new();
        s.selected = 0; // pitch
        adjust_param(&mut s, 1000, true);
        assert_eq!(s.pitch, PITCH_MAX, "pitch clamps at the top");
        s.selected = 2; // tract
        s.set(Param::Tract, TRACT_MIN);
        adjust_param(&mut s, 1, false);
        assert!((s.tract - (TRACT_MIN + 0.02)).abs() < 1e-4, "tract fine step 0.02");
        s.selected = 1; // vowel
        adjust_param(&mut s, -1000, true);
        assert_eq!(s.vowel, 0.0, "vowel clamps at the bottom");
    }

    #[test]
    fn mod_mapping_replaces_manual() {
        assert!((Param::Pitch.map_mod(0.0) - PITCH_MIN).abs() < 1e-3);
        assert!((Param::Pitch.map_mod(1.0) - PITCH_MAX).abs() < 1e-1);
        assert!((Param::Tract.map_mod(0.0) - TRACT_MIN).abs() < 1e-6);
        assert!((Param::Level.map_mod(2.0) - 1.0).abs() < 1e-6, "clamped above");
        let s = VoxState::new();
        assert_eq!(s.effective(Param::Level, None), Param::Level.default_value());
    }

    #[test]
    fn syllable_parsing_reads_consonant_and_vowel() {
        let ha = parse_syllable("ha").unwrap();
        assert_eq!(ha.vowel, Vowel::A);
        assert!(matches!(ha.onset, Onset::Fricative { .. }), "h is a fricative");
        let ppy = parse_syllable("ppy").unwrap();
        assert_eq!(ppy.vowel, Vowel::I, "y reads as i");
        assert_eq!(ppy.onset, Onset::Plosive { voiced: false }, "p unvoiced stop");
        let birth = parse_syllable("birth").unwrap();
        assert_eq!(birth.vowel, Vowel::I);
        assert_eq!(birth.onset, Onset::Plosive { voiced: true }, "b voiced stop");
        let day = parse_syllable("day").unwrap();
        assert_eq!(day.onset, Onset::Plosive { voiced: true });
        assert!(parse_syllable("psst").is_none(), "no vowel → no syllable");
    }

    #[test]
    fn lyric_splits_on_space_and_hyphen() {
        // hyphens are the author's own split; "day" → /eɪ/ ≈ e
        let syls = parse_lyric("ha-ppy birth day");
        assert_eq!(syls.len(), 4);
        assert_eq!(syls[0].vowel, Vowel::A);
        assert_eq!(syls[3].vowel, Vowel::E);
        assert!(parse_lyric("   ").is_empty());
    }

    #[test]
    fn syllabifier_splits_plain_english() {
        // counts: the singer needs one syllable per note
        assert_eq!(syllabify("happy").len(), 2, "hap·py");
        assert_eq!(syllabify("birthday").len(), 2, "birth·day");
        assert_eq!(syllabify("forty").len(), 2, "for·ty");
        assert_eq!(syllabify("to").len(), 1);
        assert_eq!(syllabify("you").len(), 1);
        assert_eq!(syllabify("cake").len(), 1, "silent final e");
        assert_eq!(syllabify("banana").len(), 3);

        // "happy" → hap (a) · py (i), with a stop onset on the second
        let happy = syllabify("happy");
        assert_eq!(happy[0].vowel, Vowel::A);
        assert_eq!(happy[1].vowel, Vowel::I);
        assert_eq!(happy[1].onset, Onset::Plosive { voiced: false });
        // "you" → glide onset + oo vowel
        let you = syllabify("you");
        assert_eq!(you[0].onset, Onset::Glide);
        assert_eq!(you[0].vowel, Vowel::U);
        // "dear" → ee vowel
        assert_eq!(syllabify("dear")[0].vowel, Vowel::I);
    }

    #[test]
    fn plain_english_happy_birthday_aligns() {
        // the song's 25 notes need 25 syllables from plain English
        let line = "happy birthday to you happy birthday to you \
                    happy birthday dear Tube happy birthday to you";
        // (Tube is one syllable) → 6 + 6 + 6 + 6 = 24, swap the name to
        // check the two-syllable case lands 25 as the score expects.
        assert_eq!(parse_lyric(line).len(), 24);
        let forty = "happy birthday to you happy birthday to you \
                     happy birthday dear forty happy birthday to you";
        assert_eq!(parse_lyric(forty).len(), 25);
    }

    #[test]
    fn vowel_groups_map_common_digraphs() {
        assert_eq!(vowel_group_to_cardinal("oo"), Vowel::U);
        assert_eq!(vowel_group_to_cardinal("ou"), Vowel::U);
        assert_eq!(vowel_group_to_cardinal("ea"), Vowel::I);
        assert_eq!(vowel_group_to_cardinal("ay"), Vowel::E);
        assert_eq!(vowel_group_to_cardinal("oa"), Vowel::O);
        assert_eq!(vowel_group_to_cardinal("a"), Vowel::A);
    }

    #[test]
    fn onset_shape_is_bounded_and_silent_at_plosive_closure() {
        // a plosive starts closed (no voice, no noise)…
        let (v, n, _, _) = onset_shape(Onset::Plosive { voiced: false }, 0.0);
        assert_eq!((v, n), (0.0, 0.0));
        // …and is fully open/voiced by the end of any onset.
        for o in [
            Onset::None,
            Onset::Plosive { voiced: true },
            Onset::Fricative { voiced: false, cf: 6000.0 },
            Onset::Nasal,
            Onset::Glide,
        ] {
            let (v, nz, _, dr) = onset_shape(o, 1.0);
            assert!((0.0..=1.0).contains(&v));
            assert!((0.0..=1.0).contains(&nz));
            assert!((0.0..=1.0).contains(&dr));
            assert!(v > 0.5, "{:?} should be voiced at the vowel", o);
        }
    }

    #[test]
    fn formant_morph_hits_the_cardinals() {
        let a = Formants::morph(0.0);
        assert!((a.hz[0] - FORMANT_HZ[0][0]).abs() < 1e-3, "morph 0 == a");
        let u = Formants::morph(1.0);
        assert!((u.hz[1] - FORMANT_HZ[4][1]).abs() < 1e-3, "morph 1 == u");
        // i is the brightest vowel: F2 higher than a's.
        let i = Formants::of(Vowel::I);
        assert!(i.hz[1] > a.hz[1]);
        assert!((Formants::position(Vowel::A) - 0.0).abs() < 1e-6);
        assert!((Formants::position(Vowel::U) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn biquad_bandpass_passes_center_blocks_dc() {
        let sr = 48_000.0;
        let mut bp = Biquad::default();
        bp.set_bandpass(1000.0, 100.0, sr);
        // DC in → output decays to ~0 (band-pass rejects DC).
        let mut last = 0.0;
        for _ in 0..2000 {
            last = bp.process(1.0);
        }
        assert!(last.abs() < 0.05, "DC rejected, got {}", last);
        // a tone at the center frequency settles to the unity (0 dB) peak.
        // Pinning near 1.0 (not just > 0) guards the transfer function: a
        // mis-assigned numerator term shows up here as ~0.5 (−6 dB).
        let mut bp2 = Biquad::default();
        bp2.set_bandpass(1000.0, 100.0, sr);
        let mut peak: f32 = 0.0;
        for n in 0..4800 {
            let x = (std::f32::consts::TAU * 1000.0 * n as f32 / sr).sin();
            peak = peak.max(bp2.process(x).abs());
        }
        assert!((0.9..=1.1).contains(&peak), "unity-peak band-pass, got {peak}");
    }

    #[test]
    fn params_round_trip_through_toml() {
        let mut s = VoxState::new();
        s.vowel = 0.6;
        s.tract = 1.2;
        s.lyric = Some("ha ppy".into());
        s.refresh_syllables();
        s.srcs[1] = SourceAddr::parse("lfo/0/s1");
        s.notes_src = SourceAddr::parse("sequencer/0/t1");
        let toml = state::to_toml_string(&snapshot_params(&s)).expect("serializes");
        let back: state::VoxParams = toml::from_str(&toml).expect("parses");
        let mut s2 = VoxState::new();
        apply_params(&mut s2, &back);
        assert!((s2.vowel - 0.6).abs() < 1e-6);
        assert!((s2.tract - 1.2).abs() < 1e-6);
        assert_eq!(s2.lyric.as_deref(), Some("ha ppy"));
        assert_eq!(s2.syllables.len(), 2);
        assert_eq!(
            s2.srcs[1].as_ref().map(|a| a.to_string()),
            Some("lfo/0/s1".into())
        );
        assert_eq!(
            s2.notes_src.as_ref().map(|a| a.to_string()),
            Some("sequencer/0/t1".into())
        );
        // empty params (old save) keeps defaults
        let empty: state::VoxParams = toml::from_str("").expect("parses");
        let mut s3 = VoxState::new();
        apply_params(&mut s3, &empty);
        assert_eq!(s3.pitch, Param::Pitch.default_value());
    }

    #[test]
    fn undo_slots_round_trip_values_and_bindings() {
        use crate::undo::{ParamUndo, ParamValue as V};
        let mut s = VoxState::new();
        s.set_param(1, V::F32(0.5));
        assert_eq!(s.get_param(1), Some(V::F32(0.5)), "vowel value");
        s.set_param(SRC_SLOT_BASE, V::Src(Some("lfo/0/s1".into())));
        assert_eq!(
            s.srcs[0].as_ref().map(|a| a.to_string()),
            Some("lfo/0/s1".into())
        );
        // the notes row is the last ROWS entry (slot index 6)
        let notes_slot = SRC_SLOT_BASE + 6;
        s.set_param(notes_slot, V::Src(Some("sequencer/0/t2".into())));
        assert_eq!(
            s.notes_src.as_ref().map(|a| a.to_string()),
            Some("sequencer/0/t2".into())
        );
        s.set_param(notes_slot, V::Src(None));
        assert!(s.notes_src.is_none(), "unbind notes via undo");
    }

    #[test]
    fn ex_set_handles_values_and_lyric() {
        let mut s = VoxState::new();
        let mut h = crate::undo::ParamHistory::default();
        assert!(ex_set(&mut s, &mut h, "vowel", "0.5").starts_with("vowel ="));
        assert!((s.vowel - 0.5).abs() < 1e-6);
        let msg = ex_set(&mut s, &mut h, "lyric", "happy birthday");
        assert!(msg.contains("4 syllables"), "got {}", msg);
        assert_eq!(s.syllables.len(), 4);
        assert_eq!(ex_set(&mut s, &mut h, "lyric", ""), "lyric cleared");
        assert!(s.lyric.is_none());
        assert!(ex_set(&mut s, &mut h, "vowel", "nope").contains("not a number"));
        assert!(ex_set(&mut s, &mut h, "wat", "1").contains("Unknown setting"));
    }

    #[test]
    fn norm_and_text_cover_every_row() {
        for p in ROWS {
            let v = p.default_value();
            let n = norm(p, v);
            assert!((0.0..=1.0).contains(&n), "{:?} norm {} out of range", p, n);
        }
        assert_eq!(param_text(Param::Level, 0.5), "50%");
        assert_eq!(param_text(Param::Notes, 0.0), "");
        assert_eq!(vowel_name(0.0), "a");
        assert_eq!(vowel_name(1.0), "u");
    }
}
