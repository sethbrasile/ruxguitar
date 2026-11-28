//! Ruxguitar - Guitar Pro tablature parser and MIDI generator
//!
//! This library provides:
//! - Parsing of Guitar Pro 4/5 (.gp4, .gp5) files
//! - Parsing of TabIt (.tbt) files
//! - MIDI event generation from parsed songs
//! - Thread-safe audio engine for playback integration
//!
//! # Example - Parsing and MIDI Generation
//!
//! ```no_run
//! use ruxguitar::{parse_gp_data, MidiBuilder};
//! use std::sync::Arc;
//!
//! let file_data = std::fs::read("song.gp5").unwrap();
//! let song = parse_gp_data(&file_data).unwrap();
//! let song_arc = Arc::new(song);
//! let midi_events = MidiBuilder::new().build_for_song(&song_arc);
//! ```
//!
//! # Example - Thread-Safe Audio Engine (for Tauri, etc.)
//!
//! Requires the `playback` feature.
//!
//! ```no_run
//! # #[cfg(feature = "playback")]
//! # fn main() {
//! use ruxguitar::{parse_gp_data, AudioEngine};
//! use std::sync::Arc;
//!
//! let file_data = std::fs::read("song.gp5").unwrap();
//! let song = parse_gp_data(&file_data).unwrap();
//! let engine = AudioEngine::new(Arc::new(song), 120, 100, None).unwrap();
//!
//! engine.play().unwrap();
//! // ... later
//! engine.pause().unwrap();
//! engine.stop().unwrap();
//! # }
//! # #[cfg(not(feature = "playback"))]
//! # fn main() {}
//! ```

pub mod audio;
pub mod error;
pub mod parser;

// Re-export main types for convenience
pub use audio::tbt_playback::{TbtAttack, TbtPlayback, TbtPlaybackTrack};
#[cfg(feature = "playback")]
pub use audio::{
    audio_engine::{AudioEngine, AudioState},
    midi_player::AudioPlayer,
};
pub use audio::{
    midi_builder::MidiBuilder,
    midi_event::{MidiEvent, MidiEventType},
    midi_player_params::MidiPlayerParams,
    midi_sequencer::MidiSequencer,
    prepared_score::PreparedScore,
    FIRST_TICK,
};
pub use error::RuxError;
pub use parser::song_parser::{
    parse_gp_data, Beat, BeatEffects, Duration, Measure, MeasureHeader, MidiChannel, Note,
    NoteEffect, Song, Tempo, TimeSignature, Track, QUARTER_TIME,
};
pub use parser::tbt_parser::{is_tbt_file, parse_tbt_data, tbt_to_song, TbtSong};
pub use parser::tbt_timeline::{ExactTick, TbtRatioRun, TbtStop, TbtTimeline, TbtTrackTimeline};
