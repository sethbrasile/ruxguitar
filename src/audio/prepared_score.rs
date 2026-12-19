use crate::audio::midi_builder::MidiBuilder;
use crate::audio::midi_event::{MidiEvent, MidiEventType};
use crate::parser::song_parser::Song;
use std::sync::Arc;

/// A score ready for playback, independent of any audio device.
///
/// It holds the sorted event trace together with the indexes a seek needs:
/// the tempo changes and the channel messages (program and controller
/// changes), both in score order.
#[derive(Debug, Clone)]
pub struct PreparedScore {
    // Retain the builder's allocation and share it with the live sequencer.
    events: Arc<Vec<MidiEvent>>,
    first_tempo: u32,
    track_count: Option<usize>,
    tempo_changes: Arc<[(u32, u32)]>, // (tick, BPM) in score order
    messages: Arc<[MidiEvent]>,       // Restorable channel settings
    // Present for GP measure navigation, which only the player does.
    #[cfg_attr(not(feature = "playback"), allow(dead_code))]
    song: Option<Arc<Song>>,
}

impl PreparedScore {
    /// A Guitar Pro score: events from `MidiBuilder::build_for_song`, played
    /// on one synthesizer, starting at the song tempo.
    pub fn from_song(song: Arc<Song>) -> Self {
        let first_tempo = song.tempo.value;
        Self::from_song_with_tempo(song, first_tempo)
    }

    /// A TabIt score with one synthesizer per track.
    ///
    /// # Panics
    ///
    /// Panics if the events are out of tick order or `track_count` is zero.
    pub fn from_tbt_events(events: Vec<MidiEvent>, track_count: usize, first_tempo: u32) -> Self {
        Self::new(events, Some(track_count), first_tempo, None)
    }

    /// A Guitar Pro score whose first tempo is given by the caller.
    pub(crate) fn from_song_with_tempo(song: Arc<Song>, first_tempo: u32) -> Self {
        let events = MidiBuilder::new().build_for_song(&song);
        Self::new(events, None, first_tempo, Some(song))
    }

    pub(crate) fn new(
        events: Vec<MidiEvent>,
        track_count: Option<usize>,
        first_tempo: u32,
        song: Option<Arc<Song>>,
    ) -> Self {
        assert!(track_count != Some(0), "a TabIt score needs a track");
        assert!(
            events.windows(2).all(|w| w[0].tick <= w[1].tick),
            "events must be sorted by tick"
        );
        let tempo_changes = events
            .iter()
            .filter_map(|event| match event.event {
                MidiEventType::TempoChange(bpm) => Some((event.tick, bpm)),
                _ => None,
            })
            .collect();
        let messages = events
            .iter()
            .filter(|event| event.restores_channel_state())
            .cloned()
            .collect();
        Self {
            events: Arc::new(events),
            first_tempo,
            track_count,
            tempo_changes,
            messages,
            song,
        }
    }

    #[allow(clippy::missing_const_for_fn)]
    pub fn events(&self) -> &[MidiEvent] {
        &self.events
    }

    #[cfg(feature = "playback")]
    pub(super) fn shared_events(&self) -> Arc<Vec<MidiEvent>> {
        self.events.clone()
    }

    pub const fn first_tempo(&self) -> u32 {
        self.first_tempo
    }

    /// `Some` for TabIt (one synthesizer per track), `None` for Guitar Pro.
    pub const fn track_count(&self) -> Option<usize> {
        self.track_count
    }

    /// The tick of the last event, 0 when the score is empty.
    pub fn end_tick(&self) -> u32 {
        self.events.last().map_or(0, |event| event.tick)
    }

    /// The tempo in effect when playback starts at `tick`: the last tempo
    /// change strictly before it, else the first tempo. A change exactly at
    /// `tick` is left for the renderer to fire.
    pub fn tempo_at(&self, tick: u32) -> u32 {
        let before = self.tempo_changes.partition_point(|&(at, _)| at < tick);
        self.tempo_changes[..before]
            .last()
            .map_or(self.first_tempo, |&(_, bpm)| bpm)
    }

    /// The tempo the score gives from `tick` on: the last tempo change at or
    /// before it, else the first tempo. Unlike [`PreparedScore::tempo_at`]
    /// a change exactly at `tick` counts, which is what a display wants.
    pub fn tempo_from(&self, tick: u32) -> u32 {
        let through = self.tempo_changes.partition_point(|&(at, _)| at <= tick);
        self.tempo_changes[..through]
            .last()
            .map_or(self.first_tempo, |&(_, bpm)| bpm)
    }

    /// Program, pitch and controller settings strictly before `tick`, in
    /// score order. Restoring state skips note messages, hold pedal, all
    /// sound off and all notes off. Those play only at their original time.
    pub fn state_before(&self, tick: u32) -> &[MidiEvent] {
        let before = self.messages.partition_point(|event| event.tick < tick);
        &self.messages[..before]
    }

    /// Restore the state for the played portion, including a change on
    /// its last tick. Before tick zero only the initial tempo applies.
    #[cfg(feature = "playback")]
    pub(super) fn state_through(&self, played: Option<u32>) -> (u32, &[MidiEvent]) {
        let Some(tick) = played else {
            return (self.first_tempo, &[]);
        };
        let end = self.messages.partition_point(|event| event.tick <= tick);
        (self.tempo_from(tick), &self.messages[..end])
    }

    #[cfg(feature = "playback")]
    pub(crate) const fn song(&self) -> Option<&Arc<Song>> {
        self.song.as_ref()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn tempo_score() -> PreparedScore {
        PreparedScore::from_tbt_events(
            vec![
                MidiEvent::new_midi_message(1, 0, 0, 0xC0, 30, 0),
                MidiEvent::new_note_on(960, 0, 45, 95, 0),
                MidiEvent::new_tempo_change(16_320, 245),
                MidiEvent::new_midi_message(16_320, 0, 0, 0xB0, 7, 20),
                MidiEvent::new_tempo_change(17_040, 172),
                MidiEvent::new_note_off(18_000, 0, 45, 0),
            ],
            1,
            160,
        )
    }

    #[test]
    fn tempo_at_uses_changes_strictly_before_the_target() {
        let s = tempo_score();
        assert_eq!(s.tempo_at(0), 160);
        assert_eq!(s.tempo_at(16_320), 160); // the change at the target is the renderer's to fire
        assert_eq!(s.tempo_at(16_321), 245);
        assert_eq!(s.tempo_at(16_560), 245);
        assert_eq!(s.tempo_at(17_041), 172);
    }

    #[test]
    fn tempo_from_counts_a_change_at_the_target() {
        let s = tempo_score();
        assert_eq!(s.tempo_from(0), 160);
        assert_eq!(s.tempo_from(16_319), 160);
        assert_eq!(s.tempo_from(16_320), 245);
        assert_eq!(s.tempo_from(17_039), 245);
        assert_eq!(s.tempo_from(17_040), 172);
        assert_eq!(s.tempo_from(u32::MAX), 172);
    }

    #[test]
    fn state_before_holds_only_messages_in_order() {
        let s = tempo_score();
        assert_eq!(s.state_before(16_320).len(), 1);
        assert_eq!(s.state_before(16_321).len(), 2);
        assert!(s
            .state_before(u32::MAX)
            .iter()
            .all(MidiEvent::is_midi_message));
        assert_eq!(s.end_tick(), 18_000);
        assert_eq!(s.track_count(), Some(1));
    }

    fn tbt_score(path: &str) -> PreparedScore {
        let source = crate::parse_tbt_data(&std::fs::read(path).unwrap()).unwrap();
        let playback = crate::TbtPlayback::from_parsed(&source).unwrap();
        let events = MidiBuilder::new().build_for_tbt(&playback).unwrap();
        PreparedScore::from_tbt_events(events, playback.tracks.len(), playback.tempo)
    }

    #[test]
    fn real_files_report_their_tempo_after_a_seek_target() {
        let take_on_me = tbt_score("test-files/Take On Me (2).tbt");
        let ave_maria = tbt_score("test-files/Ave Maria (Acoustic Guitar).tbt");
        assert_eq!(take_on_me.tempo_at(16_560), 245);
        assert_eq!(take_on_me.tempo_at(16_319), 160);
        assert_eq!(ave_maria.tempo_at(623_280), 165);
    }
}
