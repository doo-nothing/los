<p align="center">
  <img src="docs/logo.svg" width="190" alt="Los">
</p>

**A modular groovebox that lives in your terminal.** Every module is its
own process in its own tmux pane, wired together over shared memory. Edit
patterns with vi grammar. Patch modulation like a Eurorack. No DAW, no
plugins, no mouse required (but the mouse works too).

![the console playing one bar of the house drone, seamlessly looping](docs/demo.gif)

**[🔊 the house drone with sound — and a tour of the fx rack →](docs/demo.mp4)**

- **vi grammar, on sequences** — `3x`, `yw`, `ct4`, visual mode, registers,
  `.` repeat, `u` undo. Everywhere. Macros too: `qa…q` records a
  performance gesture, `@a` fires it on the next bar.
- **Weird on purpose** — per-step probability, eight playhead cycle modes
  (pingpong, drunk, prime-jump…), generative fills, and a 139-scale
  microtonal library with Scala `.scl` import.
- **Cable-colored patching** — bind any parameter to any output with `@`;
  the connection wears one color at both ends.
- **MATHs** — a [Make Noise Maths](https://www.makenoisemusic.com/synthesizers/maths)
  homage: 0.5 ms–25 min (or zero) times, vari-response curves, cycling,
  slew, EOR/EOC self-patching, vactrol plucks into a low-pass gate.
- **Processes, not threads** — modules talk over POSIX shared memory; tmux
  is the window manager; kill a pane and the session heals.

## Quick start

```sh
cargo install --path .

los new    # fresh session, pre-patched melody + bass — Space is the noise button
los        # resume your most recent save
```

`Ctrl-b` + arrows moves between panes. One dialect everywhere: `hjkl`
moves and adjusts, counts and `Shift` go coarse, `@` patches, `u`/`Ctrl-r`
undoes, `:` for ex commands, `?` for help. Wheel, click, drag work too.

First five minutes: [docs/tour.md](docs/tour.md) · every key:
[docs/keybindings.md](docs/keybindings.md) · the sequencer, in depth:
[docs/sequencer.md](docs/sequencer.md)

## The rig

| Module | What it does |
|--------|--------------|
| **sequencer** | 8 tracks × up to 128 steps × 8 pattern slots, Euclidean rhythms, probability, cycle modes, scales (microtonal, `.scl` import), per-step mod cables, macros + a macro lane — [the full tour](docs/sequencer.md) |
| **voice** (`sto`) | STO-style osc: waveshaping, sub, FM, vactrol-ish low-pass gate |
| **swarm** | CS-80-flavored brass pad: 7 detuned saws, ladder filter, chords |
| **vox** | Formant singing voice: glottal source through a morphing formant bank, vibrato, breath — bind a sequencer track and give it a lyric line and it sings the words ([examples/happy-birthday.toml](examples/happy-birthday.toml)) |
| **elements** | Mutable Instruments Elements port: bow/blow/strike into a modal resonator |
| **rings** | Mutable Instruments Rings port: modal/sympathetic/string/FM resonator + the string-synth easter egg |
| **dpo** | Make Noise DPO-style complex oscillator: FM, sync, fold, strike |
| **sampler** | Reels from a-u.supply + a Morphagene-style designer, kit mode |
| **dld** | 4ms Dual Looping Delay: clock-locked, holds, reverse |
| **wasp** | Doepfer A-124 multimode filter with the EDP Wasp dirt |
| **lfo** | Batumi-style quad LFO: free/quad/phase/div, 8 outputs |
| **tides** | Mutable Instruments Tides port: slopes/LFO/oscillator, four related outputs |
| **peaks** | Mutable Instruments Peaks port: 808 drums, envelopes, tap LFO, number station |
| **branches** | Mutable Instruments Branches port: probabilistic note routing, toggle/latch |
| **grids** | Mutable Instruments Grids port: the topographic drum map, euclid mode |
| **edges** | Mutable Instruments Edges port: quad chiptune, NES noise + triangle |
| **frames** | Mutable Instruments Frames port: keyframer + coupled poly LFO |
| **streams** | Mutable Instruments Streams port: dual dynamics gate (vactrol LPG, compressor, follower, lorenz) |
| **stages** | Mutable Instruments Stages port: 6-segment generator (envelopes, LFOs, sequencer, S&H) |
| **marbles** | Mutable Instruments Marbles port: stochastic t/x random sampler with déjà-vu loop |
| **warps** | Mutable Instruments Warps port: meta-modulator (ring-mod, wavefold, XOR, vocoder) |
| **braids** | Mutable Instruments Braids port: the complete macro-oscillator — all 48 firmware models (analog waveforms, sync/sub/triple, ring-mod, swarm, comb, toy, digital filters, vosim/vowel/fof, harmonics, FM family, plucked/bowed/blown/fluted, struck bell/drum, kick/snare/cymbal, wavetables, noise, granular cloud, particle, digital modulation, question-mark) |
| **clouds** | Mutable Instruments Clouds port: granular processor (grains, diffuser, reverb, freeze) |
| **plaits** | Mutable Instruments Plaits port: the full macro-oscillator engine bank — all 16 firmware engines (noise, FM, virtual-analog, chord, waveshaping, additive, swarm, grain, wavetable, modal, string, bass/snare/hi-hat drums, particle, speech) |
| **envelope** (`maths`) | 6 function generators: trig/gate/cycle, slew, pluck, SUM/OR/INV, EOR/EOC, audio-rate out |
| **mixer** | Auto-discovers sources, per-track meters, clip warning, tape out (`los record`) |
| **scope** | Braille/half-block/bars/dots renderers, level trigger, taps any signal |
| **conductor** | Save/load, add/remove modules at runtime, routing overview |
| **badge** | The faceplate. Breathes with the beat, sleeps when you stop |

## Under the hood

```
sequencer ──events──▶ ┌──────────────┐ ◀──events── (any consumer)
voice ──audio ring──▶ │  POSIX SHM    │ ◀──audio ring── envelope
envelope ──modbus──▶  │  manifest     │ ──modbus──▶ voice, scope, …
                      │  transport    │
                      └──────────────┘
                             ▲
            mixer scans the manifest, mixes every ring → speakers
```

Bindings are stable names (`envelope/0/eoc`), not channel numbers — patches
survive restarts, dead modules get reaped, the session never wedges. Saves
are TOML. Protocol + module contract: [DESIGN.md](DESIGN.md) · visual
language: [docs/plans/design-language.md](docs/plans/design-language.md)

```
src/
  main.rs     CLI entry — dispatch, ctl, ps, record
  modules/    the runnable panes: sequencer, voice, mixer, envelope,
              scope, tone, badge, conductor — and template, the
              commented worked example for writing your own
  ui/         shared TUI kit: theme, vi keys, : command line, @ picker, undo
  ipc/        POSIX shared memory (manifest, rings, modbus, transport)
              and modulation routing
  session/    save/load state, house layout, tmux wrapper
```

Fresh sessions open already playing **the house drone** — a slow,
evolving A-minor piece that runs itself through a ~7-minute, 128-bar
form: eight macro "sections" (theme, build, shimmer, thin, a bass-only
passage, a 90 BPM peak, a swelling return, a 58 BPM outro) walked by
the macro lane, with probability and pushed notes keeping every bar
alive, a drunk modulation track strolling the filterbank's window, and
a ping-pong bass running 12 steps against 16. It's a worked example of
the sequencer's depth as much as a patch — and it ships as a loadable
song file too: [examples/house-drone.toml](examples/house-drone.toml),
next to [examples/first-song.toml](examples/first-song.toml), a heavily
annotated minimal song to copy from.

![the fx rack: the delay's tap ladders answering the pattern, the filterbank strolling](docs/demo-fx.gif)

The fourth window is a **tape deck** (Tascam 4-track × OP-1): six
tracks recording the mix or any single source, varispeed, loop
overdubs, reverse, fader automation lanes, bounce, and export to
`~/Music/los/` — fresh sessions arrive with track 1 armed and the
tape ready to capture the full form top to tail, so `r` is a song. An optional `tools/los-rave`
helper reprocesses takes through RAVE neural models (the `vintage`
model is a credible cassette).

A second kind of voice, the **swarm** (after the CS-80), turns one
sequencer track into Vangelis chords: seven detuned saws through a
resonant ladder whose cutoff *swells* open on every note, three of them
stacked into selectable chord spreads and fanned across the field. Its
bloom is a patchable source (`swarm/N/swl`); `los add swarm` and pick a
chord. `cargo run --example swarmdemo` writes a four-chord demo patch.

Fx modules (the **delay**, after the Buchla 288, and the
**filterbank**, after the 296e) consume any audio source you point them
at — a voice directly (insert: that strip leaves the console), or one
of the mixer's two **send buses** (`sa`/`sb` rows on every strip; the
fx module's own strip is the return). Fresh sessions open with the fx
rack pre-cabled on a second tmux window: sends feeding the delay and
the filterbank, a MATHs LFO breathing the bank's spectrum, and a second
sequencer whose tracks can step fx params without touching the voices.
Their DSP is part Rust, part Faust ([docs/writing-dsp.md](docs/writing-dsp.md)).

Patches are code, too: `cargo run --example worldends` rebuilds a
complete four-voice session from typed Rust — a glacial E♭-minor fugue
on Britney Spears' *Till the World Ends* (46 BPM, the chant hook as
subject, an answer a fifth below, a tenor in augmentation, a pedal that
breathes via pattern slots and macros). Every knob is a serde field, so
the compiler type-checks the composition. `examples/worldends.rs` is
the worked example of composing for the rig from outside it.

## Composing by prompt

The rig built for hands turns out to be a remarkably promptable
instrument: a complete song — patterns, sections, the bar-by-bar
arrangement, every cable — is one TOML file, and the whole audition
loop is three commands:

```sh
los check song.toml                   # every problem at once, with did-you-means
los render song.toml take.wav        # headless one-shot: spawn, record, tear down
los audit take.wav --song song.toml  # the take in numbers: RMS arc per section
```

An LLM agent (or you, in a different mood) writes the file, reads the
audit table, changes one thing, renders again. Why this works, the full
schema with musical meanings, form recipes, and prompting tips:
[docs/composing.md](docs/composing.md). Agents start at
[AGENTS.md](AGENTS.md); humans copying a starting point want
[examples/first-song.toml](examples/first-song.toml).

Adding a module touches `src/modules/` plus a few registration points —
[docs/writing-a-module.md](docs/writing-a-module.md) is the guide and
`src/modules/template.rs` the worked example ([CONTRIBUTING.md](CONTRIBUTING.md)
has the house rules).

## Status

v1: vi grammar, dynamic routing, the Maths build-out, undo everywhere,
module lifecycle, mouse, the design pass. Next: more voices, FX,
orca-ish sequencer tricks — [roadmap](docs/plans/roadmap.md).

Rust, [ratatui](https://ratatui.rs) + crossterm + cpal. macOS today
(POSIX SHM + tmux; Linux should be close).

## Hacking

`just check` — clippy (`-D warnings`) + tests. `just demo` — re-records
the GIF/mp4 above ([vhs](https://github.com/charmbracelet/vhs) + ffmpeg);
`just demo-state NAME` records from your own saved session instead.
`los record 16 take.wav` bounces the master mix of any running session.
`los check song.toml` validates a state file offline — every problem at
once (typo'd keys, bad mod-source addresses, out-of-range params,
undefined macros in the lane), no session needed; `los load` runs the
same gate before it touches tmux. `los audit take.wav --song song.toml`
analyzes a render offline — windowed RMS with a sparkline column, peak/
crest/dynamic-arc summary, and per-section dynamics aligned to the macro
lane — numbers an agent (or a human without speakers) can read instead
of listening.

