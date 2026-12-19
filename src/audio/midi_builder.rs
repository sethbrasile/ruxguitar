/// Thanks to `TuxGuitar` for the reference implementation in `MidiSequenceParser.java`
use crate::audio::midi_event::MidiEvent;
use crate::audio::FIRST_TICK;
use crate::parser::song_parser::{
    Beat, BendEffect, BendPoint, HarmonicType, Measure, MeasureHeader, MidiChannel, Note, NoteType,
    Song, Track, TremoloBarEffect, TripletFeel, MIN_VELOCITY, QUARTER_TIME, SEMITONE_LENGTH,
    VELOCITY_INCREMENT,
};
use std::sync::Arc;

const DEFAULT_DURATION_DEAD: u32 = 30;
const DEFAULT_DURATION_PM: u32 = 60;
const DEFAULT_BEND: f32 = 64.0;
const DEFAULT_BEND_SEMI_TONE: f32 = 2.75;

pub const NATURAL_FREQUENCIES: [(i32, i32); 6] = [
    (12, 12), //AH12 (+12 frets)
    (9, 28),  //AH9 (+28 frets)
    (5, 24),  //AH5 (+24 frets)
    (7, 19),  //AH7 (+19 frets)
    (4, 28),  //AH4 (+28 frets)
    (3, 31),  //AH3 (+31 frets)
];

pub struct MidiBuilder {
    events: Vec<MidiEvent>, // events accumulated during build
}

impl Default for MidiBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiBuilder {
    pub const fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub fn build_for_tbt(
        self,
        playback: &crate::audio::tbt_playback::TbtPlayback,
    ) -> Result<Vec<MidiEvent>, crate::RuxError> {
        crate::audio::tbt_playback::build_tbt_events(playback)
    }

    /// Parse song and record events
    pub fn build_for_song(mut self, song: &Arc<Song>) -> Vec<MidiEvent> {
        for (track_id, track) in song.tracks.iter().enumerate() {
            log::debug!("building events for track {track_id}");
            let midi_channel = song
                .midi_channels
                .iter()
                .find(|c| c.channel_id == track.channel_id)
                .unwrap_or_else(|| {
                    panic!(
                        "midi channel {} not found for track {}",
                        track.channel_id, track_id
                    )
                });
            self.add_track_events(
                song.tempo.value,
                track_id,
                track,
                &song.measure_headers,
                midi_channel,
            );
        }
        // Sort events by tick
        self.events.sort_by_key(|event| event.tick);
        self.events
    }

    fn add_track_events(
        &mut self,
        song_tempo: u32,
        track_id: usize,
        track: &Track,
        measure_headers: &[MeasureHeader],
        midi_channel: &MidiChannel,
    ) {
        // add MIDI control events for the track channel
        self.add_track_channel_midi_control(track_id, midi_channel);

        let strings = &track.strings;
        let mut prev_tempo = song_tempo;
        assert_eq!(track.measures.len(), measure_headers.len());
        let mut uses_triplet_feel = false;
        for (measure, measure_header) in track.measures.iter().zip(measure_headers) {
            // add song info events once for all tracks
            if track_id == 0 {
                // change tempo if necessary
                let measure_tempo = measure_header.tempo.value;
                if measure_tempo != prev_tempo {
                    let tick = measure_header.start;
                    self.add_tempo_change(tick, measure_tempo);
                    prev_tempo = measure_tempo;
                }
            }
            self.add_beat_events(
                track_id,
                track,
                measure,
                measure_header,
                midi_channel,
                strings,
            );
            if measure_header.triplet_feel != TripletFeel::None {
                uses_triplet_feel = true;
            }
        }
        if uses_triplet_feel {
            log::warn!("Triplet feel not supported on track {track_id}");
        }
    }

    fn add_beat_events(
        &mut self,
        track_id: usize,
        track: &Track,
        measure: &Measure,
        measure_header: &MeasureHeader,
        midi_channel: &MidiChannel,
        strings: &[(i32, i32)],
    ) {
        let measure_id = measure.voices[0].measure_index as usize;
        for voice in &measure.voices {
            let beats = &voice.beats;
            for (beat_id, beat) in beats.iter().enumerate() {
                if beat.empty || beat.notes.is_empty() {
                    continue;
                }
                // extract surrounding beats
                let previous_beat = if beat_id == 0 {
                    None
                } else {
                    beats.get(beat_id - 1)
                };
                let next_beat = beats.get(beat_id + 1).or_else(|| {
                    // check next measure if it was the last beat
                    track
                        .measures
                        .get(voice.measure_index as usize + 1)
                        .and_then(|next_measure| next_measure.voices[0].beats.first())
                });
                self.add_notes(
                    track_id,
                    track,
                    measure_id,
                    measure_header,
                    midi_channel,
                    previous_beat,
                    beat_id,
                    beat,
                    next_beat,
                    strings,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_notes(
        &mut self,
        track_id: usize,
        track: &Track,
        measure_id: usize,
        measure_header: &MeasureHeader,
        midi_channel: &MidiChannel,
        previous_beat: Option<&Beat>,
        beat_id: usize,
        beat: &Beat,
        next_beat: Option<&Beat>,
        strings: &[(i32, i32)],
    ) {
        let channel_id = midi_channel.channel_id;
        let tempo = measure_header.tempo.value;
        // TODO when to use effect channel instead?
        assert!(channel_id < 16);
        let track_offset = track.offset;
        let beat_duration = beat.duration.time();
        let stroke = &beat.effect.stroke;
        let _stroke_increment = stroke.increment_for_duration(beat_duration);
        for note in &beat.notes {
            if note.kind != NoteType::Tie {
                let (string_id, string_tuning) = strings[note.string as usize - 1];
                assert_eq!(string_id, i32::from(note.string));

                // note starts on beat
                let mut note_start = beat.start;

                // apply effects on duration
                let mut duration = apply_duration_effect(
                    track,
                    measure_id,
                    beat_id,
                    note,
                    next_beat,
                    tempo,
                    beat_duration,
                );
                assert_ne!(duration, 0);

                // TODO apply stroke effect

                // surrounding notes on the same string on the previous & next beat
                let previous_note =
                    previous_beat.and_then(|b| b.notes.iter().find(|n| n.string == note.string));
                let next_note =
                    next_beat.and_then(|b| b.notes.iter().find(|n| n.string == note.string));

                // pack with beat to propagate duration
                let next_note = next_beat.zip(next_note);

                // apply effects on velocity
                let velocity = apply_velocity_effect(note, previous_note, midi_channel);

                // apply effects on key
                if let Some(key) = self.add_key_effect(
                    track_id,
                    track_offset,
                    string_tuning,
                    &mut note_start,
                    &mut duration,
                    tempo,
                    note,
                    next_note,
                    velocity,
                    midi_channel,
                ) {
                    self.add_note(
                        track_id,
                        key,
                        note_start,
                        duration,
                        velocity,
                        i32::from(channel_id),
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_key_effect(
        &mut self,
        track_id: usize,
        track_offset: i32,
        string_tuning: i32,
        note_start: &mut u32,
        duration: &mut u32,
        tempo: u32,
        note: &Note,
        next_note_beat: Option<(&Beat, &Note)>,
        velocity: i16,
        midi_channel: &MidiChannel,
    ) -> Option<i32> {
        let channel_id = i32::from(midi_channel.channel_id);
        let is_percussion = midi_channel.is_percussion();

        // compute key without effect
        let initial_key = track_offset + i32::from(note.value) + string_tuning;

        // key with effect
        let mut key = initial_key;

        // fade in
        if note.effect.fade_in {
            let mut expression = 31;
            let expression_increment = 1;
            let mut tick = *note_start;
            let tick_increment = *duration / ((127 - expression) / expression_increment);
            while tick < (*note_start + *duration) && expression < 127 {
                self.add_expression(tick, track_id, channel_id, expression as i32);
                tick += tick_increment;
                expression += expression_increment;
            }
            // normalize the expression
            self.add_expression(*note_start + *duration, track_id, channel_id, 127);
        }

        // grace note
        if let Some(grace) = &note.effect.grace {
            let grace_key = track_offset + i32::from(grace.fret) + string_tuning;
            let grace_length = grace.duration_time() as u32;
            let grace_velocity = grace.velocity;
            let grace_duration = if grace.is_dead {
                apply_static_duration(tempo, DEFAULT_DURATION_DEAD, grace_length)
            } else {
                grace_length
            };
            let on_beat_duration = *note_start - grace_length;
            if grace.is_on_beat || on_beat_duration < QUARTER_TIME {
                *note_start = note_start.saturating_add(grace_length);
                *duration = duration.saturating_sub(grace_length);
            }
            self.add_note(
                track_id,
                grace_key,
                *note_start - grace_length,
                grace_duration,
                grace_velocity,
                channel_id,
            );
        }

        // trill
        if let Some(trill) = &note.effect.trill {
            if !is_percussion {
                let trill_key = track_offset + i32::from(trill.fret) + string_tuning;
                let mut trill_length = trill.duration.time();

                let trill_tick_limit = *note_start + *duration;
                let mut real_key = false;
                let mut tick = *note_start;

                let mut counter = 0;
                while tick + 10 < trill_tick_limit {
                    if tick + trill_length >= trill_tick_limit {
                        trill_length = trill_tick_limit - tick - 1;
                    }
                    let iter_key = if real_key { initial_key } else { trill_key };
                    self.add_note(track_id, iter_key, tick, trill_length, velocity, channel_id);
                    real_key = !real_key;
                    tick += trill_length;
                    counter += 1;
                }
                if counter == 0 {
                    // No room for a trill note (e.g. an on-beat grace used up the
                    // duration): publish the main note once, as for a plain note.
                    self.add_note(
                        track_id,
                        initial_key,
                        *note_start,
                        *duration,
                        velocity,
                        channel_id,
                    );
                }

                // all notes published - the caller does not need to publish the note
                return None;
            }
        }

        // tremolo picking
        if let Some(tremolo_picking) = &note.effect.tremolo_picking {
            let mut tp_length = tremolo_picking.duration.time();
            let mut tick = *note_start;
            let tp_tick_limit = *note_start + *duration;
            let mut counter = 0;
            while tick + 10 < tp_tick_limit {
                if tick + tp_length >= tp_tick_limit {
                    tp_length = tp_tick_limit - tick - 1;
                }
                self.add_note(track_id, initial_key, tick, tp_length, velocity, channel_id);
                tick += tp_length;
                counter += 1;
            }
            if counter == 0 {
                // No room for a tremolo note (e.g. an on-beat grace used up the
                // duration): publish the main note once, as for a plain note.
                self.add_note(
                    track_id,
                    initial_key,
                    *note_start,
                    *duration,
                    velocity,
                    channel_id,
                );
            }
            // all notes published - the caller does not need to publish the note
            return None;
        }

        // bend
        if let Some(bend_effect) = &note.effect.bend {
            if !is_percussion {
                self.add_bend(track_id, *note_start, *duration, channel_id, bend_effect);
            }
        }

        // tremolo bar
        if let Some(tremolo_bar) = &note.effect.tremolo_bar {
            if !is_percussion {
                self.add_tremolo_bar(track_id, *note_start, *duration, channel_id, tremolo_bar);
            }
        }

        // slide
        if let Some(_slide) = &note.effect.slide {
            if !is_percussion {
                if let Some((next_beat, next_note)) = next_note_beat {
                    let value_1 = i32::from(note.value);
                    let value_2 = i32::from(next_note.value);

                    let tick1 = *note_start;
                    let tick2 = next_beat.start;

                    // make slide
                    let distance: i32 = value_2 - value_1;
                    let length: i32 = (tick2 - tick1) as i32;
                    let points = length / (QUARTER_TIME / 8) as i32;
                    for p_offset in 1..=points {
                        let tone = ((length / points) * p_offset) * distance / length;
                        let bend = DEFAULT_BEND + (tone as f32 * DEFAULT_BEND_SEMI_TONE * 2.0);
                        let bend_tick = tick1 as i32 + (length / points) * p_offset;
                        self.add_pitch_bend(bend_tick as u32, track_id, channel_id, bend as i32);
                    }

                    // normalise the bend
                    self.add_pitch_bend(tick2, track_id, channel_id, DEFAULT_BEND as i32);
                }
            }
        }

        // vibrato
        if note.effect.vibrato && !is_percussion {
            self.add_vibrato(track_id, *note_start, *duration, channel_id);
        }

        // harmonic
        if let Some(harmonic) = &note.effect.harmonic {
            if !is_percussion {
                match harmonic.kind {
                    HarmonicType::Natural => {
                        for (harmonic_value, harmonic_frequency) in NATURAL_FREQUENCIES {
                            if note.value % 12 == (harmonic_value % 12) as i16 {
                                key = (initial_key + harmonic_frequency) - i32::from(note.value);
                                break;
                            }
                        }
                    }
                    HarmonicType::Semi => {
                        let velocity = MIN_VELOCITY.max(velocity - VELOCITY_INCREMENT * 3);
                        self.add_note(
                            track_id,
                            initial_key,
                            *note_start,
                            *duration,
                            velocity,
                            channel_id,
                        );
                        key = initial_key + NATURAL_FREQUENCIES[0].1;
                    }
                    HarmonicType::Artificial | HarmonicType::Pinch => {
                        key = initial_key + NATURAL_FREQUENCIES[0].1;
                    }
                    HarmonicType::Tapped => {
                        if let Some(right_hand_fret) = harmonic.right_hand_fret {
                            for (harmonic_value, harmonic_frequency) in NATURAL_FREQUENCIES {
                                if i16::from(right_hand_fret) - note.value == harmonic_value as i16
                                {
                                    key = initial_key + harmonic_frequency;
                                    break;
                                }
                            }
                        }
                    }
                }
                if key - 12 > 0 {
                    let velocity = MIN_VELOCITY.max(velocity - VELOCITY_INCREMENT * 4);
                    self.add_note(
                        track_id,
                        key - 12,
                        *note_start,
                        *duration,
                        velocity,
                        channel_id,
                    );
                }
            }
        }

        Some(key)
    }

    fn add_vibrato(&mut self, track_id: usize, start: u32, duration: u32, channel_id: i32) {
        let end = start + duration;
        let mut next_start = start;
        while next_start < end {
            next_start = if next_start + 160 > end {
                end
            } else {
                next_start + 160
            };
            self.add_pitch_bend(next_start, track_id, channel_id, DEFAULT_BEND as i32);

            next_start = if next_start + 160 > end {
                end
            } else {
                next_start + 160
            };
            let value = DEFAULT_BEND + DEFAULT_BEND_SEMI_TONE / 2.0;
            self.add_pitch_bend(next_start, track_id, channel_id, value as i32);
        }
        self.add_pitch_bend(next_start, track_id, channel_id, DEFAULT_BEND as i32);
    }

    fn add_bend(
        &mut self,
        track_id: usize,
        start: u32,
        duration: u32,
        channel_id: i32,
        bend: &BendEffect,
    ) {
        for (point_id, point) in bend.points.iter().enumerate() {
            let value =
                DEFAULT_BEND + (f32::from(point.value) * DEFAULT_BEND_SEMI_TONE / SEMITONE_LENGTH);
            let value = value.clamp(0.0, 127.0) as i32;
            let bend_start = start + point.get_time(duration);
            self.add_pitch_bend(bend_start, track_id, channel_id, value);

            // look ahead to next bend point
            if let Some(next_point) = bend.points.get(point_id + 1) {
                let next_value = DEFAULT_BEND
                    + (f32::from(next_point.value) * DEFAULT_BEND_SEMI_TONE / SEMITONE_LENGTH);
                self.process_next_bend_values(
                    track_id,
                    channel_id,
                    value,
                    next_value as i32,
                    bend_start,
                    start,
                    next_point,
                    duration,
                );
            }
        }
        self.add_pitch_bend(start + duration, track_id, channel_id, DEFAULT_BEND as i32);
    }

    #[allow(clippy::too_many_arguments)]
    fn process_next_bend_values(
        &mut self,
        track_id: usize,
        channel_id: i32,
        mut value: i32,
        next_value: i32,
        mut bend_start: u32,
        start: u32,
        next_point: &BendPoint,
        duration: u32,
    ) {
        if value != next_value {
            let next_bend_start = start + next_point.get_time(duration);
            let width = (next_bend_start - bend_start) as f32 / (next_value - value).abs() as f32;
            let width = width as u32;
            // ascending
            if value < next_value {
                while value < next_value {
                    value += 1;
                    bend_start += width;
                    // clamp to 127
                    let value = value.min(127);
                    self.add_pitch_bend(bend_start, track_id, channel_id, value);
                }
            }
            // descending
            if value > next_value {
                while value > next_value {
                    value -= 1;
                    bend_start += width;
                    // clamp to 0
                    let value = value.max(0);
                    self.add_pitch_bend(bend_start, track_id, channel_id, value);
                }
            }
        }
    }

    fn add_tremolo_bar(
        &mut self,
        track_id: usize,
        start: u32,
        duration: u32,
        channel_id: i32,
        tremolo_bar: &TremoloBarEffect,
    ) {
        for (point_id, point) in tremolo_bar.points.iter().enumerate() {
            let value = DEFAULT_BEND + (f32::from(point.value) * DEFAULT_BEND_SEMI_TONE * 2.0);
            let value = value.clamp(0.0, 127.0) as i32;
            let bend_start = start + point.get_time(duration);
            self.add_pitch_bend(bend_start, track_id, channel_id, value);

            // look ahead to next bend point
            if let Some(next_point) = tremolo_bar.points.get(point_id + 1) {
                let next_value =
                    DEFAULT_BEND + (f32::from(next_point.value) * DEFAULT_BEND_SEMI_TONE * 2.0);
                self.process_next_bend_values(
                    track_id,
                    channel_id,
                    value,
                    next_value as i32,
                    bend_start,
                    start,
                    next_point,
                    duration,
                );
            }
        }
        self.add_pitch_bend(start + duration, track_id, channel_id, DEFAULT_BEND as i32);
    }

    fn add_note(
        &mut self,
        track_id: usize,
        key: i32,
        start: u32,
        duration: u32,
        velocity: i16,
        channel: i32,
    ) {
        let note_on = MidiEvent::new_note_on(start, track_id, key, velocity, channel);
        self.add_event(note_on);
        // An on-beat grace can consume the whole duration of the main note.
        let tick = start.saturating_add(duration.max(1));
        let note_off = MidiEvent::new_note_off(tick, track_id, key, channel);
        self.add_event(note_off);
    }

    fn add_tempo_change(&mut self, tick: u32, tempo: u32) {
        let event = MidiEvent::new_tempo_change(tick, tempo);
        self.add_event(event);
    }

    fn add_bank_selection(&mut self, tick: u32, track_id: usize, channel: i32, bank: i32) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x00, bank);
        self.add_event(event);
    }

    fn add_volume_selection(&mut self, tick: u32, track_id: usize, channel: i32, volume: i32) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x27, volume);
        self.add_event(event);
    }

    fn add_expression_selection(
        &mut self,
        tick: u32,
        track_id: usize,
        channel: i32,
        expression: i32,
    ) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x2B, expression);
        self.add_event(event);
    }

    fn add_chorus_selection(&mut self, tick: u32, track_id: usize, channel: i32, chorus: i32) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x5D, chorus);
        self.add_event(event);
    }

    fn add_reverb_selection(&mut self, tick: u32, track_id: usize, channel: i32, reverb: i32) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x5B, reverb);
        self.add_event(event);
    }

    fn add_pitch_bend(&mut self, tick: u32, track_id: usize, channel: i32, value: i32) {
        // GP uses a value between 0 and 128
        // MIDI uses a value between 0 and 16383 (128 * 128)
        let midi_value = value * 128;

        // the bend value must be split into two bytes and sent to the synthesizer.
        let data1 = midi_value & 0x7F;
        let data2 = midi_value >> 7;
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xE0, data1, data2);
        self.add_event(event);
    }

    fn add_expression(&mut self, tick: u32, track_id: usize, channel: i32, expression: i32) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x0B, expression);
        self.add_event(event);
    }

    fn add_program_selection(&mut self, tick: u32, track_id: usize, channel: i32, program: i32) {
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xC0, program, 0);
        self.add_event(event);
    }

    fn add_pitch_bend_range(&mut self, tick: u32, track_id: usize, channel: i32) {
        // RPN MSB: Select RPN group (usually 0)
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x65, 0);
        self.add_event(event);

        // RPN LSB: Select RPN 0/0 (Pitch Bend Sensitivity)
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x64, 0);
        self.add_event(event);

        // Data Entry MSB: Set the value (Pitch Bend Range)
        // 12 semitones for the guitar
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x06, 12);
        self.add_event(event);

        // Data Entry LSB: Cents (usually 0)
        let event = MidiEvent::new_midi_message(tick, track_id, channel, 0xB0, 0x26, 0);
        self.add_event(event);
    }

    fn add_track_channel_midi_control(&mut self, track_id: usize, midi_channel: &MidiChannel) {
        let channel_id = midi_channel.channel_id;
        // publish MIDI control messages for the track channel at the start
        let info_tick = FIRST_TICK;
        self.add_volume_selection(
            info_tick,
            track_id,
            i32::from(channel_id),
            i32::from(midi_channel.volume),
        );
        self.add_expression_selection(info_tick, track_id, i32::from(channel_id), 127);
        self.add_chorus_selection(
            info_tick,
            track_id,
            i32::from(channel_id),
            i32::from(midi_channel.chorus),
        );
        self.add_reverb_selection(
            info_tick,
            track_id,
            i32::from(channel_id),
            i32::from(midi_channel.reverb),
        );
        self.add_bank_selection(
            info_tick,
            track_id,
            i32::from(channel_id),
            i32::from(midi_channel.bank),
        );
        self.add_program_selection(
            info_tick,
            track_id,
            i32::from(channel_id),
            midi_channel.instrument,
        );
        self.add_pitch_bend_range(info_tick, track_id, i32::from(channel_id));
    }

    fn add_event(&mut self, event: MidiEvent) {
        self.events.push(event);
    }
}

fn apply_velocity_effect(
    note: &Note,
    previous_note: Option<&Note>,
    midi_channel: &MidiChannel,
) -> i16 {
    let effect = &note.effect;
    let mut velocity = note.velocity;

    if !midi_channel.is_percussion() && previous_note.is_some_and(|n| n.effect.hammer) {
        velocity = MIN_VELOCITY.max(velocity - 25);
    }

    if effect.ghost_note {
        velocity = MIN_VELOCITY.max(velocity - VELOCITY_INCREMENT);
    } else if effect.accentuated_note {
        velocity = MIN_VELOCITY.max(velocity + VELOCITY_INCREMENT);
    } else if effect.heavy_accentuated_note {
        velocity = MIN_VELOCITY.max(velocity + VELOCITY_INCREMENT * 2);
    }
    velocity.min(127)
}

fn apply_duration_effect(
    track: &Track,
    measure_id: usize,
    beat_id: usize,
    note: &Note,
    first_next_beat: Option<&Beat>,
    tempo: u32,
    mut duration: u32,
) -> u32 {
    let note_type = &note.kind;
    let next_beats_in_next_measures = track.measures[measure_id..]
        .iter()
        .flat_map(|m| m.voices[0].beats.iter())
        .skip(beat_id + 1); // skip current and previous beats

    // handle chains of tie notes
    for next_beat in next_beats_in_next_measures {
        // filter for only next notes on matching string
        if let Some(next_note) = next_beat.notes.iter().find(|n| n.string == note.string) {
            if next_note.kind == NoteType::Tie {
                duration += next_beat.duration.time();
            } else {
                // stop chain
                break;
            }
        } else {
            // break chain of tie notes
            break;
        }
    }
    // hande let-ring
    if let Some(first_next_beat) = first_next_beat {
        if note.effect.let_ring {
            duration += first_next_beat.duration.time();
        }
    }
    if note_type == &NoteType::Dead {
        return apply_static_duration(tempo, DEFAULT_DURATION_DEAD, duration);
    }
    if note.effect.palm_mute {
        return apply_static_duration(tempo, DEFAULT_DURATION_PM, duration);
    }
    if note.effect.staccato {
        return (duration as f32 * 50.0 / 100.00) as u32;
    }
    duration
}

fn apply_static_duration(tempo: u32, duration: u32, maximum: u32) -> u32 {
    let value = tempo * duration / 60;
    value.min(maximum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::midi_event::MidiEventType;
    use crate::parser::song_parser::{
        Duration, GraceEffect, NoteEffect, Song, TremoloPickingEffect, TrillEffect, Voice,
    };
    use crate::parser::song_parser_tests::parse_gp_file;
    use crate::parser::tbt_parser::{parse_tbt_data, tbt_to_song};
    use crate::RuxError;
    use std::collections::HashSet;
    use std::io::Read;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    fn parse_tab_file(file_path: &str) -> Result<Song, RuxError> {
        let mut file = std::fs::File::open(file_path)?;
        let mut file_data: Vec<u8> = vec![];
        file.read_to_end(&mut file_data)?;
        if file_path.ends_with(".tbt") {
            parse_tbt_data(&file_data).and_then(|tbt| tbt_to_song(&tbt))
        } else {
            crate::parser::song_parser::parse_gp_data(&file_data)
        }
    }

    #[test]
    fn on_beat_grace_preserves_the_main_note_release() {
        use MidiEventType::{NoteOff, NoteOn};

        // A 16th has 120 ticks left after the grace; a 32nd has none.
        for (beat_value, release_tick) in [(16, 1200), (32, 1081)] {
            let mut note = Note::new(NoteEffect {
                grace: Some(GraceEffect {
                    is_on_beat: true,
                    duration: 2, // 120 ticks
                    fret: 1,
                    velocity: 95,
                    ..Default::default()
                }),
                ..Default::default()
            });
            note.kind = NoteType::Normal;
            note.value = 3;
            let beat = Beat {
                start: 960,
                duration: Duration {
                    value: beat_value,
                    ..Default::default()
                },
                notes: vec![note],
                ..Default::default()
            };
            let measure = Measure {
                voices: vec![Voice {
                    beats: vec![beat],
                    measure_index: 0,
                }],
                ..Default::default()
            };
            let song = Song {
                midi_channels: vec![MidiChannel {
                    channel_id: 0,
                    effect_channel_id: 1,
                    instrument: 0,
                    volume: 100,
                    balance: 64,
                    chorus: 0,
                    reverb: 0,
                    phaser: 0,
                    tremolo: 0,
                    bank: 0,
                }],
                measure_headers: vec![MeasureHeader::default()],
                tracks: vec![Track {
                    strings: vec![(1, 64)],
                    measures: vec![measure],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let events = MidiBuilder::new().build_for_song(&Arc::new(song));
            let notes: Vec<_> = events
                .into_iter()
                .filter(|e| matches!(e.event, NoteOn(..) | NoteOff(..)))
                .map(|e| (e.tick, e.event))
                .collect();
            assert_eq!(
                notes,
                [
                    (960, NoteOn(0, 65, 95)),
                    (1080, NoteOff(0, 65)),
                    (1080, NoteOn(0, 67, 95)),
                    (release_tick, NoteOff(0, 67)),
                ],
                "beat value {beat_value}"
            );
        }
    }

    /// One-track, one-measure song on a single string tuned to 64.
    fn grace_test_song(beats: Vec<Beat>) -> Song {
        Song {
            midi_channels: vec![MidiChannel {
                channel_id: 0,
                effect_channel_id: 1,
                instrument: 0,
                volume: 100,
                balance: 64,
                chorus: 0,
                reverb: 0,
                phaser: 0,
                tremolo: 0,
                bank: 0,
            }],
            measure_headers: vec![MeasureHeader::default()],
            tracks: vec![Track {
                strings: vec![(1, 64)],
                measures: vec![Measure {
                    voices: vec![Voice {
                        beats,
                        measure_index: 0,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// A 32nd main note (fret 3, key 67) at tick 960 whose on-beat 32nd grace
    /// (fret 1, key 65) uses up its whole duration.
    fn exhausted_32nd_beat(effect: NoteEffect) -> Beat {
        let mut note = Note::new(NoteEffect {
            grace: Some(GraceEffect {
                is_on_beat: true,
                duration: 2, // 120 ticks
                fret: 1,
                velocity: 95,
                ..Default::default()
            }),
            ..effect
        });
        note.kind = NoteType::Normal;
        note.value = 3;
        Beat {
            start: 960,
            duration: Duration {
                value: 32,
                ..Default::default()
            },
            notes: vec![note],
            ..Default::default()
        }
    }

    fn note_events(song: Song) -> Vec<(u32, MidiEventType)> {
        use MidiEventType::{NoteOff, NoteOn};
        MidiBuilder::new()
            .build_for_song(&Arc::new(song))
            .into_iter()
            .filter(|e| matches!(e.event, NoteOn(..) | NoteOff(..)))
            .map(|e| (e.tick, e.event))
            .collect()
    }

    fn assert_every_note_on_released(notes: &[(u32, MidiEventType)]) {
        use MidiEventType::{NoteOff, NoteOn};
        for (i, (on_tick, event)) in notes.iter().enumerate() {
            if let NoteOn(channel, key, _) = event {
                assert!(
                    notes[i + 1..].iter().any(|(off_tick, e)| {
                        *off_tick > *on_tick && *e == NoteOff(*channel, *key)
                    }),
                    "note-on {key} at {on_tick} has no later note-off: {notes:?}"
                );
            }
        }
    }

    #[test]
    fn exhausted_tremolo_picked_note_does_not_panic() {
        use MidiEventType::{NoteOff, NoteOn};
        let beat = exhausted_32nd_beat(NoteEffect {
            tremolo_picking: Some(TremoloPickingEffect {
                duration: Duration {
                    value: 32,
                    ..Default::default()
                },
            }),
            ..Default::default()
        });
        let notes = note_events(grace_test_song(vec![beat]));
        assert_every_note_on_released(&notes);
        assert_eq!(
            notes,
            [
                (960, NoteOn(0, 65, 95)),
                (1080, NoteOff(0, 65)),
                (1080, NoteOn(0, 67, 95)),
                (1081, NoteOff(0, 67)),
            ]
        );
    }

    #[test]
    fn exhausted_trill_note_does_not_panic() {
        use MidiEventType::{NoteOff, NoteOn};
        let beat = exhausted_32nd_beat(NoteEffect {
            trill: Some(TrillEffect {
                fret: 5,
                duration: Duration {
                    value: 32,
                    ..Default::default()
                },
            }),
            ..Default::default()
        });
        let notes = note_events(grace_test_song(vec![beat]));
        assert_every_note_on_released(&notes);
        assert_eq!(
            notes,
            [
                (960, NoteOn(0, 65, 95)),
                (1080, NoteOff(0, 65)),
                (1080, NoteOn(0, 67, 95)),
                (1081, NoteOff(0, 67)),
            ]
        );
    }

    /// Observation, not a target. An exhausted 32nd main note (key 67) is
    /// released 1 tick after its note-on at 1080, which is the start of the
    /// next beat. When that beat plays the same key, its note-on at 1080 sorts
    /// before the exhausted note's note-off at 1081, and the synthesizer's
    /// note-off ends every voice on that channel and key, so the following
    /// note sounds for 1 tick instead of until 1200.
    #[test]
    #[ignore = "documents tabthat-ktb item 2; behaviour pending a decision"]
    fn exhausted_note_release_cuts_a_following_same_pitch_note() {
        use MidiEventType::{NoteOff, NoteOn};
        let mut next = Note::new(NoteEffect::default());
        next.kind = NoteType::Normal;
        next.value = 3;
        let next_beat = Beat {
            start: 1080,
            duration: Duration {
                value: 32,
                ..Default::default()
            },
            notes: vec![next],
            ..Default::default()
        };
        let beats = vec![exhausted_32nd_beat(NoteEffect::default()), next_beat];
        let key_67: Vec<_> = note_events(grace_test_song(beats))
            .into_iter()
            .filter(|(_, e)| matches!(e, NoteOn(_, 67, _) | NoteOff(_, 67)))
            .collect();
        eprintln!("key 67 events: {key_67:?}");
        assert_eq!(
            key_67,
            [
                (1080, NoteOn(0, 67, 95)), // exhausted main note
                (1080, NoteOn(0, 67, 95)), // following beat
                (1081, NoteOff(0, 67)),    // exhausted note's release ends both
                (1200, NoteOff(0, 67)),    // following beat's own release
            ]
        );
    }

    #[test]
    fn test_midi_events_for_all_files() {
        let test_dir = Path::new("test-files");
        let gold_dir = Path::new("test-files/gold-generated-midi");
        for entry in std::fs::read_dir(test_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                continue;
            }
            let extension = path.extension().unwrap();
            if extension != "gp5" && extension != "gp4" && extension != "tbt" {
                continue;
            }
            let file_name = path.file_name().unwrap().to_str().unwrap();
            let file_path = path.to_str().unwrap();
            eprintln!("Parsing file: {file_name}");
            if extension == "tbt" {
                // Historical gold files were generated from the GP projection's
                // fixed-cell clock. TBT playback now uses the source ruler.
                let source = crate::parse_tbt_data(&std::fs::read(file_path).unwrap()).unwrap();
                let playback = crate::TbtPlayback::from_parsed(&source).unwrap();
                let events = MidiBuilder::new().build_for_tbt(&playback).unwrap();
                assert!(!events.is_empty(), "No TBT events found for {file_name}");
                assert!(events.windows(2).all(|w| w[0].tick <= w[1].tick));
                assert_eq!(events[0].tick, 1);
                continue;
            }
            let song = parse_tab_file(file_path)
                .unwrap_or_else(|err| panic!("Failed to parse file: {file_name}\n{err}"));
            let song = Arc::new(song);
            let builder = MidiBuilder::new();
            let events = builder.build_for_song(&song);
            assert!(!events.is_empty(), "No events found for {file_name}");

            // assert sorted by tick
            assert!(events.windows(2).all(|w| w[0].tick <= w[1].tick));
            assert_eq!(events[0].tick, 1);

            // check against golden file
            let gold_file_path = gold_dir.join(format!("{file_name}.txt"));
            if !gold_file_path.exists() {
                // create gold file
                let mut file = std::fs::File::create(&gold_file_path).unwrap();
                for event in &events {
                    writeln!(file, "{}", print_event(event)).unwrap();
                }
            }

            // verify against gold file
            validate_gold_rendered_result(&events, gold_file_path);
        }
    }

    fn print_event(event: &MidiEvent) -> String {
        format!("{:?} {:?} {:?}", event.tick, event.event, event.track)
    }

    fn validate_gold_rendered_result(events: &[MidiEvent], gold_path: PathBuf) {
        let gold = std::fs::read_to_string(&gold_path).expect("gold file not found!");
        let mut expected_lines = events.iter().map(print_event);
        for (i1, l1) in gold.lines().enumerate() {
            let l2 = expected_lines.next().unwrap();
            if l1.trim_end() != l2.trim_end() {
                println!("## GOLD line {} ##", i1 + 1);
                println!("{}", l1.trim_end());
                println!("## ACTUAL ##");
                println!("{}", l2.trim_end());
                println!("#####");
                assert_eq!(l1, l2, "line {i1} failed for {gold_path:?}");
            }
        }
    }

    #[test]
    fn test_midi_events_for_demo_song() {
        const FILE_PATH: &str = "test-files/Demo v5.gp5";
        let song = parse_gp_file(FILE_PATH).unwrap();
        let song = Arc::new(song);
        let builder = MidiBuilder::new();
        let events = builder.build_for_song(&song);

        assert_eq!(events.len(), 4471);
        assert_eq!(events[0].tick, 1);
        assert_eq!(events.iter().last().unwrap().tick, 189_120);

        // assert number of tracks
        let track_count = song.tracks.len();
        let unique_tracks: HashSet<_> = events.iter().map(|event| event.track).collect();
        assert_eq!(unique_tracks.len(), track_count + 1); // plus None for info events

        // skip MIDI program messages
        let rhythm_track_events: Vec<_> = events
            .iter()
            .filter(|e| e.track == Some(0))
            .skip(10)
            .collect();

        // print 20 first for debugging
        // for (i, event) in rhythm_track_events.iter().enumerate().take(20) {
        //     eprintln!("{} {:?}", i, event);
        // }

        // C5 ON
        let event = &rhythm_track_events[0];
        assert_eq!(event.tick, 960);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 60, 95)));

        let event = &rhythm_track_events[1];
        assert_eq!(event.tick, 960);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 55, 95)));

        let event = &rhythm_track_events[2];
        assert_eq!(event.tick, 960);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 48, 127)));

        // C5 OFF
        let event = &rhythm_track_events[3];
        assert_eq!(event.tick, 1440);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 60)));

        let event = &rhythm_track_events[4];
        assert_eq!(event.tick, 1440);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 55)));

        let event = &rhythm_track_events[5];
        assert_eq!(event.tick, 1440);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 48)));

        // single note `3` on string `1` (E2)
        let event = &rhythm_track_events[6];
        assert_eq!(event.tick, 1440);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 48, 95)));

        // single note OFF (palm mute)
        let event = &rhythm_track_events[7];
        assert_eq!(event.tick, 1605);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 48)));

        // single note `3` on string `1` (E2)
        let event = &rhythm_track_events[8];
        assert_eq!(event.tick, 1920);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 48, 95)));

        // single note OFF (palm mute)
        let event = &rhythm_track_events[9];
        assert_eq!(event.tick, 2085);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 48)));

        // C5 ON
        let event = &rhythm_track_events[10];
        assert_eq!(event.tick, 2400);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 60, 95)));

        let event = &rhythm_track_events[11];
        assert_eq!(event.tick, 2400);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 55, 95)));

        let event = &rhythm_track_events[12];
        assert_eq!(event.tick, 2400);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 48, 127)));

        // skip MIDI program messages
        let solo_track_events: Vec<_> = events
            .iter()
            .filter(|e| e.track == Some(1))
            .skip(10)
            .collect();

        //print 100 first for debugging
        for (i, event) in solo_track_events.iter().enumerate().take(100) {
            eprintln!("{i} {event:?}");
        }

        // trill ON
        let event = &solo_track_events[0];
        assert_eq!(event.tick, 12480);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 72, 95)));

        // trill OFF
        let event = &solo_track_events[1];
        assert_eq!(event.tick, 12720);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 72)));

        // trill ON
        let event = &solo_track_events[2];
        assert_eq!(event.tick, 12720);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 69, 95)));

        // trill OFF
        let event = &solo_track_events[3];
        assert_eq!(event.tick, 12960);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 69)));

        // trill ON
        let event = &solo_track_events[4];
        assert_eq!(event.tick, 12960);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 72, 95)));

        // trill OFF
        let event = &solo_track_events[5];
        assert_eq!(event.tick, 13200);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 72)));

        // pass some trill notes...

        // trill ON
        let event = &solo_track_events[30];
        assert_eq!(event.tick, 16080);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 69, 95)));

        // trill OFF
        let event = &solo_track_events[31];
        assert_eq!(event.tick, 16319);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 69)));

        // tremolo ON
        let event = &solo_track_events[32];
        assert_eq!(event.tick, 16320);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 60, 95)));

        // tremolo OFF
        let event = &solo_track_events[33];
        assert_eq!(event.tick, 16440);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 60)));

        // tremolo ON
        let event = &solo_track_events[34];
        assert_eq!(event.tick, 16440);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 60, 95)));

        // tremolo OFF
        let event = &solo_track_events[35];
        assert_eq!(event.tick, 16560);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 60)));

        // tremolo ON
        let event = &solo_track_events[36];
        assert_eq!(event.tick, 16560);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 60, 95)));

        // tremolo OFF
        let event = &solo_track_events[37];
        assert_eq!(event.tick, 16680);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 60)));

        // pass tremolo notes...

        // tremolo ON
        let event = &solo_track_events[62];
        assert_eq!(event.tick, 18120);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 60, 95)));

        // tremolo OFF
        let event = &solo_track_events[63];
        assert_eq!(event.tick, 18239);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 60)));

        // note ON
        let event = &solo_track_events[64];
        assert_eq!(event.tick, 66240);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 63, 95)));

        // note OFF
        let event = &solo_track_events[65];
        assert_eq!(event.tick, 66720);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 63)));

        // note ON hammer
        let event = &solo_track_events[66];
        assert_eq!(event.tick, 66720);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 65, 70)));

        // note OFF hammer
        let event = &solo_track_events[67];
        assert_eq!(event.tick, 67200);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 65)));

        // note ON
        let event = &solo_track_events[68];
        assert_eq!(event.tick, 67200);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOn(2, 67, 95)));

        // note OFF
        let event = &solo_track_events[69];
        assert_eq!(event.tick, 67680);
        assert_eq!(event.track, Some(1));
        assert!(matches!(event.event, MidiEventType::NoteOff(2, 67)));

        // MIDI message bend
        let event = &solo_track_events[70];
        assert_eq!(event.tick, 67680);
        assert_eq!(event.track, Some(1));
        assert!(matches!(
            event.event,
            MidiEventType::MidiMessage(2, 224, 0, 64)
        ));
    }

    #[test]
    fn test_midi_events_for_bleed() {
        const FILE_PATH: &str = "test-files/Meshuggah - Bleed.gp5";
        let song = parse_gp_file(FILE_PATH).unwrap();
        let song = Arc::new(song);
        let builder = MidiBuilder::new();
        let events = builder.build_for_song(&song);

        assert_eq!(events.len(), 43754);
        assert_eq!(events[0].tick, 1);
        assert_eq!(events.iter().last().unwrap().tick, 795_840);

        // assert number of tracks
        let track_count = song.tracks.len();
        let unique_tracks: HashSet<_> = events.iter().map(|event| event.track).collect();
        assert_eq!(unique_tracks.len(), track_count);

        // skip MIDI program messages
        let rhythm_track_events: Vec<_> = events
            .iter()
            .filter(|e| e.track == Some(0))
            .skip(10)
            .collect();

        // print 60 first for debugging
        // for (i, event) in rhythm_track_events.iter().enumerate().take(100) {
        //     eprintln!("{} {:?}", i, event);
        // }

        let event = &rhythm_track_events[44];
        assert_eq!(event.tick, 4800);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[45];
        assert_eq!(event.tick, 4915);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 39)));

        let event = &rhythm_track_events[46];
        assert_eq!(event.tick, 5040);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[47];
        assert_eq!(event.tick, 5155);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 39)));

        let event = &rhythm_track_events[48];
        assert_eq!(event.tick, 5280);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[49];
        assert_eq!(event.tick, 5395);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 39)));

        let event = &rhythm_track_events[50];
        assert_eq!(event.tick, 5400);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[51];
        assert_eq!(event.tick, 5515);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 39)));

        let event = &rhythm_track_events[52];
        assert_eq!(event.tick, 5520);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[50];
        assert_eq!(event.tick, 5400);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[51];
        assert_eq!(event.tick, 5515);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 39)));

        let event = &rhythm_track_events[52];
        assert_eq!(event.tick, 5520);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 39, 95)));

        let event = &rhythm_track_events[53];
        assert_eq!(event.tick, 5635);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 39)));
    }

    #[test]
    fn test_midi_events_for_tbt_aguado_study() {
        const FILE_PATH: &str = "test-files/Aguado - Study 1.tbt";
        let song = parse_tab_file(FILE_PATH).unwrap();
        let song = Arc::new(song);
        let builder = MidiBuilder::new();
        let events = builder.build_for_song(&song);

        // Basic structure assertions
        assert_eq!(events.len(), 376);
        assert_eq!(events[0].tick, 1);
        assert_eq!(events.iter().last().unwrap().tick, 48960);

        // Assert single track (classical guitar piece)
        let track_count = song.tracks.len();
        assert_eq!(track_count, 1);
        let unique_tracks: HashSet<_> = events.iter().map(|event| event.track).collect();
        assert_eq!(unique_tracks.len(), 1); // only track 0

        // Skip MIDI program/setup messages (first 10 events)
        let note_events: Vec<_> = events.iter().skip(10).collect();

        // First note: A3 (MIDI 57) at tick 960
        let event = &note_events[0];
        assert_eq!(event.tick, 960);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 57, 95)));

        // Note off for A3 at tick 1200
        let event = &note_events[1];
        assert_eq!(event.tick, 1200);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOff(0, 57)));

        // Second note: C4 (MIDI 60) at tick 1200
        let event = &note_events[2];
        assert_eq!(event.tick, 1200);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 60, 95)));

        // Third note: E4 (MIDI 64) at tick 1440
        let event = &note_events[4];
        assert_eq!(event.tick, 1440);
        assert_eq!(event.track, Some(0));
        assert!(matches!(event.event, MidiEventType::NoteOn(0, 64, 95)));

        // Last note off: A2 (MIDI 45) at the corrected source boundary.
        let last_event = events.iter().last().unwrap();
        assert_eq!(last_event.tick, 48960);
        assert!(matches!(last_event.event, MidiEventType::NoteOff(0, 45)));
    }
}
