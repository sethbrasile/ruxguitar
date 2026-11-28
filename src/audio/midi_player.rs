use crate::audio::midi_event::MidiEvent;
use crate::audio::midi_event::MidiEventType;
use crate::audio::midi_player_params::MidiPlayerParams;
use crate::audio::midi_sequencer::MidiSequencer;
use crate::audio::prepared_score::PreparedScore;
use crate::parser::song_parser::Song;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::DefaultStreamConfigError;
use rustysynth::{SoundFont, Synthesizer, SynthesizerSettings};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch::Sender;

/// Default sound font file is embedded in the binary (6MB)
const TIMIDITY_SOUND_FONT: &[u8] = include_bytes!("../../resources/TimGM6mb.sf2");

pub struct AudioPlayer {
    is_playing: bool,
    score: PreparedScore,         // Events, tempo and channel-state indexes
    stream: Option<OutputStream>, // Audio output stream (not Send/Sync)
    sequencer: Arc<Mutex<MidiSequencer>>, // Need a handle to reset sequencer
    player_params: Arc<Mutex<MidiPlayerParams>>, // Use to communicate play changes to sequencer
    synthesizers: Arc<Mutex<Vec<Synthesizer>>>, // One synth per track for TBT
    keep_ready: bool,
    sound_font: Arc<SoundFont>,    // Sound font for synthesizer
    beat_sender: Arc<Sender<u32>>, // Notify beat changes
}

impl AudioPlayer {
    pub fn new(
        song: Arc<Song>,
        song_tempo: u32,
        tempo_percentage: u32,
        sound_font_file: Option<PathBuf>,
        beat_sender: Arc<Sender<u32>>,
    ) -> Self {
        Self::from_prepared(
            PreparedScore::from_song_with_tempo(song, song_tempo),
            tempo_percentage,
            sound_font_file,
            beat_sender,
        )
    }

    /// Initialize the native player with the exact trace from `build_for_tbt`.
    pub fn new_with_tbt_events(
        song: Arc<Song>,
        song_tempo: u32,
        tempo_percentage: u32,
        sound_font_file: Option<PathBuf>,
        beat_sender: Arc<Sender<u32>>,
        events: Vec<MidiEvent>,
        track_count: usize,
    ) -> Self {
        assert!(track_count > 0);
        Self::from_prepared(
            PreparedScore::new(events, Some(track_count), song_tempo, Some(song)),
            tempo_percentage,
            sound_font_file,
            beat_sender,
        )
    }

    /// Initialize TabIt playback without a source score or GP measure navigation.
    pub fn new_from_tbt_events(
        song_tempo: u32,
        tempo_percentage: u32,
        sound_font_file: Option<PathBuf>,
        beat_sender: Arc<Sender<u32>>,
        events: Vec<MidiEvent>,
        track_count: usize,
    ) -> Self {
        assert!(track_count > 0);
        Self::from_prepared(
            PreparedScore::from_tbt_events(events, track_count, song_tempo),
            tempo_percentage,
            sound_font_file,
            beat_sender,
        )
    }

    /// Initialize the player for a score prepared without an audio device.
    pub fn from_prepared(
        score: PreparedScore,
        tempo_percentage: u32,
        sound_font_file: Option<PathBuf>,
        beat_sender: Arc<Sender<u32>>,
    ) -> Self {
        // default to no solo track
        let solo_track_id = None;

        // player params
        let player_params = Arc::new(Mutex::new(MidiPlayerParams::new(
            score.first_tempo(),
            tempo_percentage,
            solo_track_id,
        )));

        // sound font setup
        let sound_font = if let Some(sound_font_file) = sound_font_file {
            let mut sf2 = File::open(sound_font_file).unwrap();
            SoundFont::new(&mut sf2).unwrap()
        } else {
            let mut sf2 = TIMIDITY_SOUND_FONT;
            SoundFont::new(&mut sf2).unwrap()
        };
        let sound_font = Arc::new(sound_font);

        let midi_sequencer = MidiSequencer::new(score.events().to_vec());

        let synthesizers = Arc::new(Mutex::new(Vec::new()));
        let sequencer = Arc::new(Mutex::new(midi_sequencer));
        Self {
            is_playing: false,
            score,
            stream: None,
            keep_ready: false,
            sequencer,
            player_params,
            synthesizers,
            sound_font,
            beat_sender,
        }
    }

    fn make_synthesizer(sound_font: Arc<SoundFont>, sample_rate: u32) -> Synthesizer {
        let synthesizer_settings = SynthesizerSettings::new(sample_rate as i32);
        let synthesizer_settings = Arc::new(synthesizer_settings);
        assert_eq!(synthesizer_settings.sample_rate, sample_rate as i32);
        Synthesizer::new(&sound_font, &synthesizer_settings).unwrap()
    }

    pub fn is_playing(&self) -> bool {
        self.is_playing
            && self
                .stream
                .as_ref()
                .is_some_and(|s| !s.failed.load(Ordering::Relaxed))
    }

    /// The ordered trace currently held by the production sequencer.
    pub fn event_trace(&self) -> Vec<MidiEvent> {
        self.sequencer.lock().unwrap().events().to_vec()
    }

    pub fn solo_track_id(&self) -> Option<usize> {
        self.player_params.lock().unwrap().solo_track_id()
    }

    pub fn toggle_solo_mode(&self, new_track_id: usize) {
        let mut params_guard = self.player_params.lock().unwrap();
        if params_guard.solo_track_id() == Some(new_track_id) {
            log::info!("Disable solo mode on track {new_track_id}");
            params_guard.set_solo_track_id(None);
        } else {
            log::info!("Enable solo mode on track {new_track_id}");
            params_guard.set_solo_track_id(Some(new_track_id));
        }
    }

    /// The score tempo in effect, before the speed percentage.
    pub fn tempo(&self) -> u32 {
        self.player_params.lock().unwrap().tempo()
    }

    /// The tempo in effect after the speed percentage.
    pub fn adjusted_tempo(&self) -> u32 {
        self.player_params.lock().unwrap().adjusted_tempo()
    }

    pub fn set_tempo_percentage(&self, new_tempo_percentage: u32) {
        let mut params_guard = self.player_params.lock().unwrap();
        params_guard.set_tempo_percentage(new_tempo_percentage);
    }

    /// Start feeding silence as soon as the document is ready. The device
    /// stays open until this player is dropped, including during Stop/Pause.
    pub fn prepare_output(&mut self) -> Result<(), String> {
        self.keep_ready = true;
        self.open_output().map_err(|err| err.to_string())
    }

    fn open_output(&mut self) -> Result<(), AudioStreamError> {
        if self
            .stream
            .as_ref()
            .is_some_and(|s| s.failed.load(Ordering::Relaxed))
        {
            self.stream.take();
            self.is_playing = false;
            self.synthesizers.lock().unwrap().clear();
        }
        if self.stream.is_none() {
            self.stream = Some(new_output_stream(self)?);
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(output) = &self.stream {
            *output.playing.lock().unwrap() = false;
        }
        if !self.keep_ready {
            self.stream.take();
        }
        self.is_playing = false;
        self.sequencer.lock().unwrap().reset_ticks();
        self.player_params
            .lock()
            .unwrap()
            .set_tempo(self.score.first_tempo());
        self.synthesizers.lock().unwrap().clear();
    }

    pub fn toggle_play(&mut self) {
        if let Err(err) = self.open_output() {
            log::error!("Failed to open audio stream: {err}");
            return;
        }
        let output = self.stream.as_ref().unwrap();
        if self.is_playing {
            *output.playing.lock().unwrap() = false;
            self.is_playing = false;
            if !self.keep_ready {
                if let Err(err) = output.stream.pause() {
                    log::error!("Failed to pause audio stream: {err}");
                }
            }
            return;
        }

        self.initialize_voices_if_needed(output.sample_rate);
        if !self.keep_ready {
            if let Err(err) = output.stream.play() {
                log::error!("Failed to start audio stream: {err}");
                return;
            }
        }
        *output.playing.lock().unwrap() = true;
        self.is_playing = true;
    }

    fn initialize_voices_if_needed(&self, sample_rate: u32) {
        let mut synthesizer_guard = self.synthesizers.lock().unwrap();
        if !synthesizer_guard.is_empty() {
            return;
        }
        *synthesizer_guard = (0..self.score.track_count().unwrap_or(1))
            .map(|_| AudioPlayer::make_synthesizer(self.sound_font.clone(), sample_rate))
            .collect();

        // A new playback run has fresh voices. Restore the tempo, controller and
        // instrument changes before a start at the cursor. The renderer handles
        // the cursor tick itself.
        let tick = self.sequencer.lock().unwrap().get_tick();
        replay_channel_state(
            &mut synthesizer_guard,
            self.score.state_before(tick),
            self.score.track_count().is_some(),
        );
        self.player_params
            .lock()
            .unwrap()
            .set_tempo(self.score.tempo_at(tick));
    }

    pub fn focus_measure(&self, measure_id: usize) {
        log::debug!("Focus audio player on measure:{measure_id}");
        let Some(song) = self.score.song() else {
            return;
        };
        let measure = &song.measure_headers[measure_id];
        let measure_start_tick = measure.start;
        let tempo = measure.tempo.value;

        // move sequencer to measure start tick
        let mut sequencer_guard = self.sequencer.lock().unwrap();
        sequencer_guard.set_tick(measure_start_tick);
        drop(sequencer_guard);

        // stop current sound
        let mut synthesizer_guard = self.synthesizers.lock().unwrap();
        for synthesizer in synthesizer_guard.iter_mut() {
            synthesizer.note_off_all(false);
        }
        drop(synthesizer_guard);

        // set tempo for focuses measure
        let mut player_params_guard = self.player_params.lock().unwrap();
        player_params_guard.set_tempo(tempo);
    }

    /// Seek to a specific tick position.
    ///
    /// Between audio callbacks, install the tempo in effect at `tick`, move
    /// the cursor, release held notes and restore every channel to the state
    /// the score gives it just before `tick`. Events at `tick` itself are
    /// left for the renderer to fire.
    pub fn seek_to_tick(&mut self, tick: u32) {
        // Exclude the callback while changing tempo, cursor and voices. Each
        // lock below is released before the next is taken, so this cannot
        // invert the callback's params -> sequencer -> synthesizers order.
        let _transport = self.stream.as_ref().map(|s| s.playing.lock().unwrap());
        self.player_params
            .lock()
            .unwrap()
            .set_tempo(self.score.tempo_at(tick));
        self.sequencer.lock().unwrap().set_tick(tick);

        // Ringing notes release naturally; none is struck again.
        let mut synthesizer_guard = self.synthesizers.lock().unwrap();
        for synthesizer in synthesizer_guard.iter_mut() {
            synthesizer.note_off_all(false);
            soft_reset_channels(synthesizer);
        }
        replay_channel_state(
            &mut synthesizer_guard,
            self.score.state_before(tick),
            self.score.track_count().is_some(),
        );
    }

    /// Get the current playback tick position.
    pub fn get_current_tick(&self) -> u32 {
        self.sequencer.lock().unwrap().get_tick()
    }

    /// Set mute state for a specific track.
    pub fn set_track_muted(&self, track_id: usize, muted: bool) {
        self.player_params
            .lock()
            .unwrap()
            .set_track_muted(track_id, muted);
    }

    /// Check if a track is muted.
    pub fn is_track_muted(&self, track_id: usize) -> bool {
        self.player_params.lock().unwrap().is_track_muted(track_id)
    }

    /// Check if a track is audible (considering both solo and mute state).
    pub fn is_track_audible(&self, track_id: usize) -> bool {
        self.player_params
            .lock()
            .unwrap()
            .is_track_audible(track_id)
    }
}

#[derive(Debug, thiserror::Error)]
enum AudioStreamError {
    #[error("audio device not found")]
    CpalDeviceNotFount,
    #[error("no output configuration found: {0}")]
    CpalOutputConfigNotFound(DefaultStreamConfigError),
    #[error("failed to build output stream: {0}")]
    StreamBuildError(String),
    #[error("failed to start stream playback: {0}")]
    StreamPlayError(String),
}

struct OutputStream {
    stream: cpal::Stream,
    sample_rate: u32,
    playing: Arc<Mutex<bool>>,
    failed: Arc<AtomicBool>,
}

/// Start the physical stream independently of the score transport.
fn new_output_stream(player: &AudioPlayer) -> Result<OutputStream, AudioStreamError> {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return Err(AudioStreamError::CpalDeviceNotFount);
    };

    let config = device
        .default_output_config()
        .map_err(AudioStreamError::CpalOutputConfigNotFound)?;

    if config.sample_format() != cpal::SampleFormat::F32 {
        return Err(AudioStreamError::StreamBuildError(format!(
            "Unsupported sample format {}",
            config.sample_format()
        )));
    }
    let stream_config: cpal::StreamConfig = config.into();
    let sample_rate = stream_config.sample_rate.0;

    log::info!(
        "Audio output stream config: {:?} ({} channels, {} Hz)",
        stream_config,
        stream_config.channels,
        stream_config.sample_rate.0
    );

    let channels = usize::from(stream_config.channels);
    let render = output_renderer(
        player.sequencer.clone(),
        player.player_params.clone(),
        player.synthesizers.clone(),
        player.score.track_count().is_some(),
        player.beat_sender.clone(),
        sample_rate,
        channels,
    );
    let playing = Arc::new(Mutex::new(false));
    // An immediate Play on a newly opened score may arrive during HDMI wake.
    // Allow half a second of silent output from open, including time already
    // spent with the score stopped. Warm plays have no additional lead-in.
    let warmup_frames = if player.keep_ready {
        sample_rate as usize / 2
    } else {
        0
    };
    let mut render = transport_output(render, playing.clone(), warmup_frames * channels);
    let failed = Arc::new(AtomicBool::new(false));
    let failed_callback = failed.clone();
    let err_fn = move |err| {
        if matches!(err, cpal::StreamError::DeviceNotAvailable) {
            failed_callback.store(true, Ordering::Relaxed);
        }
        log::error!("an error occurred on stream: {err}");
    };
    let stream = device.build_output_stream(
        &stream_config,
        move |output: &mut [f32], _: &cpal::OutputCallbackInfo| render(output),
        err_fn,
        None, // blocking stream
    );
    let stream = stream.map_err(|e| AudioStreamError::StreamBuildError(e.to_string()))?;
    if player.keep_ready {
        stream
            .play()
            .map_err(|e| AudioStreamError::StreamPlayError(e.to_string()))?;
    }
    Ok(OutputStream {
        stream,
        sample_rate,
        playing,
        failed,
    })
}

fn transport_output(
    mut render: impl FnMut(&mut [f32]),
    playing: Arc<Mutex<bool>>,
    mut warmup_samples: usize,
) -> impl FnMut(&mut [f32]) {
    move |output| {
        let playing = playing.lock().unwrap();
        let silent_count = warmup_samples.min(output.len());
        let (warmup, ready) = output.split_at_mut(silent_count);
        warmup.fill(0.0);
        warmup_samples -= silent_count;
        if *playing {
            if !ready.is_empty() {
                render(ready);
            }
        } else {
            ready.fill(0.0);
        }
    }
}

fn output_renderer(
    sequencer: Arc<Mutex<MidiSequencer>>,
    player_params: Arc<Mutex<MidiPlayerParams>>,
    synthesizers: Arc<Mutex<Vec<Synthesizer>>>,
    track_isolated: bool,
    beat_notifier: Arc<Sender<u32>>,
    sample_rate: u32,
    channel_count: usize,
) -> impl FnMut(&mut [f32]) {
    // Reuse scratch space across all segments of a device buffer.
    const MIX_FRAMES: usize = 512;
    let mut left = [0.0; MIX_FRAMES];
    let mut right = [0.0; MIX_FRAMES];
    move |output| {
        let mut params = player_params.lock().unwrap();
        let mut seq = sequencer.lock().unwrap();
        let mut synths = synthesizers.lock().unwrap();
        let mut remaining = output;
        while !remaining.is_empty() {
            let tick = seq.get_tick();
            if let Some(events) = seq.get_next_events() {
                if events.iter().any(MidiEvent::is_note_event) {
                    let _ = beat_notifier.send(tick);
                }
                for event in events {
                    apply_event(event, &mut params, &mut synths, track_isolated);
                }
            }

            // Events at the current frame have been applied. Render up to (but
            // excluding) the frame of the next event, at the tempo now in effect.
            let tempo = params.adjusted_tempo();
            let frames = (remaining.len() / channel_count)
                .min(MIX_FRAMES)
                .min(seq.frames_until_next_event(tempo, sample_rate));
            let (segment, rest) = remaining.split_at_mut(frames * channel_count);
            segment.fill(0.0);
            for synth in synths.iter_mut() {
                synth.render(&mut left[..frames], &mut right[..frames]);
                for (i, frame) in segment.chunks_exact_mut(channel_count).enumerate() {
                    if channel_count == 1 {
                        frame[0] += (left[i] + right[i]) * 0.5;
                    } else {
                        frame[0] += left[i];
                        frame[1] += right[i];
                    }
                }
            }
            seq.advance_frames(tempo, frames, sample_rate);
            remaining = rest;
        }
    }
}

fn apply_event(
    event: &MidiEvent,
    params: &mut MidiPlayerParams,
    synths: &mut [Synthesizer],
    track_isolated: bool,
) {
    let track = event.track.map(usize::from);
    let target = synth_index(event, track_isolated);
    match event.event {
        MidiEventType::TempoChange(tempo) => params.set_tempo(tempo),
        MidiEventType::NoteOn(channel, key, velocity) => {
            if track.is_none_or(|id| params.is_track_audible(id)) {
                if let Some(synth) = synths.get_mut(target) {
                    synth.note_on(channel, key, i32::from(velocity));
                }
            }
        }
        MidiEventType::NoteOff(channel, key) => {
            if let Some(synth) = synths.get_mut(target) {
                synth.note_off(channel, key);
            }
        }
        MidiEventType::MidiMessage(channel, command, data1, data2) => {
            if let Some(synth) = synths.get_mut(target) {
                synth.process_midi_message(channel, command, data1, data2);
            }
        }
    }
}

/// The synthesizer that plays `event`: its own track's for TabIt, the only
/// one for Guitar Pro.
fn synth_index(event: &MidiEvent, track_isolated: bool) -> usize {
    if track_isolated {
        event.track.map_or(0, usize::from)
    } else {
        0
    }
}

/// Send channel `messages` to the synthesizers that play them, in order.
fn replay_channel_state(synths: &mut [Synthesizer], messages: &[MidiEvent], track_isolated: bool) {
    for event in messages {
        if let MidiEventType::MidiMessage(channel, command, data1, data2) = event.event {
            if let Some(synth) = synths.get_mut(synth_index(event, track_isolated)) {
                synth.process_midi_message(channel, command, data1, data2);
            }
        }
    }
}

/// `(command, data1, data2)` messages that return every parameter
/// `Synthesizer::process_midi_message` can set to rustysynth's
/// `Channel::reset` values, without touching voices. `Synthesizer::reset`
/// would also silence ringing notes and the effect tails.
const CHANNEL_SOFT_RESET: [(i32, i32, i32); 21] = [
    // Reset all controllers: modulation 0, expression 127 << 7, hold off,
    // pitch bend centred, RPN unset.
    (0xB0, 0x79, 0),
    // Bank 0 (rustysynth adds 128 on the percussion channel), program 0.
    (0xB0, 0x00, 0),
    (0xC0, 0, 0),
    // Volume 100 << 7, pan 64 << 7, reverb send 40, chorus send 0.
    (0xB0, 0x07, 100),
    (0xB0, 0x27, 0),
    (0xB0, 0x0A, 64),
    (0xB0, 0x2A, 0),
    (0xB0, 0x5B, 40),
    (0xB0, 0x5D, 0),
    // RPN 0, pitch bend range: 2 semitones, 0 cents.
    (0xB0, 0x65, 0),
    (0xB0, 0x64, 0),
    (0xB0, 0x06, 2),
    (0xB0, 0x26, 0),
    // RPN 1, fine tune: 8192 (centred), sent as 64 << 7.
    (0xB0, 0x65, 0),
    (0xB0, 0x64, 1),
    (0xB0, 0x06, 64),
    (0xB0, 0x26, 0),
    // RPN 2, coarse tune: 0 semitones, sent as 64 (rustysynth stores data - 64).
    (0xB0, 0x65, 0),
    (0xB0, 0x64, 2),
    (0xB0, 0x06, 64),
    // Leave the RPN selector unset again.
    (0xB0, 0x79, 0),
];

fn soft_reset_channels(synth: &mut Synthesizer) {
    for channel in 0..Synthesizer::CHANNEL_COUNT as i32 {
        for &(command, data1, data2) in &CHANNEL_SOFT_RESET {
            synth.process_midi_message(channel, command, data1, data2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::prepared_score::tests::tempo_score;

    const RATE: u32 = 48_000;

    fn player(score: PreparedScore, tempo_percentage: u32) -> AudioPlayer {
        let (sender, _rx) = tokio::sync::watch::channel(0);
        AudioPlayer::from_prepared(score, tempo_percentage, None, Arc::new(sender))
    }

    // Drive the same frame clock and play/pause gate as the output device.
    // This needs no hardware.
    fn test_renderer(player: &AudioPlayer, playing: Arc<Mutex<bool>>) -> impl FnMut(usize) {
        let render = output_renderer(
            player.sequencer.clone(),
            player.player_params.clone(),
            player.synthesizers.clone(),
            player.score.track_count().is_some(),
            player.beat_sender.clone(),
            RATE,
            1,
        );
        let mut callback = transport_output(render, playing, 0);
        move |mut frames| {
            let mut buffer = [0.; 512];
            while frames > 0 {
                let n = frames.min(buffer.len());
                callback(&mut buffer[..n]);
                frames -= n;
            }
        }
    }

    #[test]
    fn seek_installs_the_tempo_in_effect_and_stop_restores_the_first() {
        let mut p = player(tempo_score(), 100);
        p.seek_to_tick(16_560);
        assert_eq!(p.tempo(), 245);
        assert_eq!(p.adjusted_tempo(), 245);
        p.set_tempo_percentage(50);
        assert_eq!(p.adjusted_tempo(), 122);
        p.seek_to_tick(16_000);
        assert_eq!(p.tempo(), 160);
        p.seek_to_tick(17_500);
        p.stop();
        assert_eq!(p.tempo(), 160);
    }

    #[test]
    fn a_seek_onto_a_change_tick_fires_that_change_once() {
        let mut p = player(tempo_score(), 100);
        p.seek_to_tick(16_320);
        assert_eq!(p.tempo(), 160);
        p.initialize_voices_if_needed(RATE);
        let mut render = test_renderer(&p, Arc::new(Mutex::new(true)));
        render(1);
        assert_eq!(p.tempo(), 245);

        let mut seq = MidiSequencer::new(tempo_score().events().to_vec());
        seq.set_tick(16_320);
        let tempo_changes = |events: &[MidiEvent]| {
            events
                .iter()
                .filter(|event| event.is_tempo_change())
                .cloned()
                .collect::<Vec<_>>()
        };
        let first = tempo_changes(seq.get_next_events().unwrap());
        assert_eq!(first, [MidiEvent::new_tempo_change(16_320, 245)]);
        assert_eq!(tempo_changes(seq.get_next_events().unwrap()), []);
    }

    /// Program and controller state at 1, changed at 5,000, on a melodic
    /// channel and the percussion channel, routed to `track`.
    fn channel_state_events(track: usize) -> Vec<MidiEvent> {
        let at = |tick, channel, command, data1, data2| {
            MidiEvent::new_midi_message(tick, track, channel, command, data1, data2)
        };
        vec![
            at(1, 0, 0xC0, 30, 0),
            at(1, 0, 0xB0, 7, 100),
            at(1, 0, 0xB0, 10, 64),
            at(5_000, 0, 0xC0, 48, 0),
            at(5_000, 0, 0xB0, 7, 20),
            at(5_000, 0, 0xB0, 10, 0),
            at(5_000, 0, 0xE0, 0, 127),  // pitch bend up
            at(5_000, 0, 0xB0, 1, 127),  // modulation
            at(5_000, 0, 0xB0, 91, 0),   // reverb
            at(5_000, 0, 0xB0, 93, 127), // chorus
            at(5_000, 0, 0xB0, 101, 0),  // RPN 0: bend range 12 semitones
            at(5_000, 0, 0xB0, 100, 0),
            at(5_000, 0, 0xB0, 6, 12),
            at(5_000, 0, 0xB0, 38, 50),
            // Every other parameter a message can set, so each soft reset
            // entry is observable by the probe below.
            at(5_000, 0, 0xB0, 0, 128), // bank 128 turns channel 0 into drums
            at(5_000, 0, 0xB0, 39, 5),
            at(5_000, 0, 0xB0, 42, 9),
            at(5_000, 0, 0xB0, 33, 9),
            at(5_000, 0, 0xB0, 11, 30), // expression
            at(5_000, 0, 0xB0, 43, 3),
            at(5_000, 0, 0xB0, 64, 127), // hold
            at(5_000, 0, 0xB0, 101, 0),  // RPN 1: fine tune
            at(5_000, 0, 0xB0, 100, 1),
            at(5_000, 0, 0xB0, 6, 80),
            at(5_000, 0, 0xB0, 38, 7),
            at(5_000, 0, 0xB0, 101, 0), // RPN 2: coarse tune +6, left selected
            at(5_000, 0, 0xB0, 100, 2),
            at(5_000, 0, 0xB0, 6, 70),
            at(5_000, 9, 0xC0, 25, 0), // TR 808 kit
            at(5_000, 9, 0xB0, 7, 20),
            at(5_000, 9, 0xB0, 10, 0),
        ]
    }

    /// Bend channel 0, play a note on each probed channel, release it halfway, and return
    /// one second of output.
    fn probe(synth: &mut Synthesizer) -> Vec<f32> {
        let mut left = vec![0.; RATE as usize];
        let mut right = vec![0.; RATE as usize];
        let half = RATE as usize / 2;
        // A bend makes the bend range audible, and a data entry with no RPN
        // selected must change nothing.
        synth.process_midi_message(0, 0xE0, 0, 96);
        synth.process_midi_message(0, 0xB0, 0x06, 100);
        synth.note_on(0, 60, 100);
        synth.note_on(9, 38, 100);
        synth.render(&mut left[..half], &mut right[..half]);
        synth.note_off(0, 60);
        synth.note_off(9, 38);
        synth.render(&mut left[half..], &mut right[half..]);
        left.into_iter().chain(right).collect()
    }

    #[test]
    fn channel_state_after_a_backward_seek_equals_a_fresh_synth() {
        let mut sf2 = TIMIDITY_SOUND_FONT;
        let font = Arc::new(SoundFont::new(&mut sf2).unwrap());
        let mut tabit_events = channel_state_events(1);
        tabit_events.insert(0, MidiEvent::new_midi_message(1, 0, 0, 0xC0, 10, 0));
        let scores = [
            // Guitar Pro: one synth receives everything.
            PreparedScore::new(channel_state_events(0), None, 120, None),
            // TabIt: each track's messages go to its own synth.
            PreparedScore::from_tbt_events(tabit_events, 2, 120),
        ];
        for score in scores {
            let track_isolated = score.track_count().is_some();
            let target = |event: &MidiEvent| {
                if track_isolated {
                    usize::from(event.track.unwrap())
                } else {
                    0
                }
            };
            let mut p = player(score.clone(), 100);
            p.initialize_voices_if_needed(RATE);
            {
                let mut synths = p.synthesizers.lock().unwrap();
                for event in score.events() {
                    if let MidiEventType::MidiMessage(channel, command, data1, data2) = event.event
                    {
                        synths[target(event)].process_midi_message(channel, command, data1, data2);
                    }
                }
            }
            p.seek_to_tick(1_900);

            let mut dirty = p.synthesizers.lock().unwrap();
            for (index, dirty) in dirty.iter_mut().enumerate() {
                let mut fresh = AudioPlayer::make_synthesizer(font.clone(), RATE);
                for event in score.state_before(1_900) {
                    if let MidiEventType::MidiMessage(channel, command, data1, data2) = event.event
                    {
                        if target(event) == index {
                            fresh.process_midi_message(channel, command, data1, data2);
                        }
                    }
                }
                let (dirty, fresh) = (probe(dirty), probe(&mut fresh));
                assert!(fresh.iter().any(|&sample| sample != 0.));
                let mismatch = dirty.iter().zip(&fresh).position(|(a, b)| a != b);
                assert_eq!(
                    mismatch, None,
                    "synth {index}, track isolated: {track_isolated}"
                );
            }
        }
    }

    #[test]
    fn fresh_voices_start_with_the_state_and_tempo_at_the_cursor() {
        let mut p = player(tempo_score(), 100);
        p.seek_to_tick(16_560);
        // A stale tempo from earlier playback must not survive new voices.
        p.player_params.lock().unwrap().set_tempo(99);
        p.initialize_voices_if_needed(RATE);
        assert_eq!(p.tempo(), 245);
        assert_eq!(p.synthesizers.lock().unwrap().len(), 1);
    }

    #[test]
    fn event_only_player_keeps_trace_and_transport() {
        let events = vec![MidiEvent::new_note_on(960, 0, 45, 95, 0)];
        let (sender, _rx) = tokio::sync::watch::channel(0);
        let mut player =
            AudioPlayer::new_from_tbt_events(120, 100, None, Arc::new(sender), events.clone(), 2);
        assert_eq!(player.event_trace(), events);
        player.seek_to_tick(120);
        assert_eq!(player.get_current_tick(), 120);
        player.set_track_muted(1, true);
        assert!(player.is_track_muted(1));
        player.focus_measure(usize::MAX);
        assert_eq!(player.get_current_tick(), 120);
        assert_eq!(player.player_params.lock().unwrap().adjusted_tempo(), 120);
        assert_eq!(player.event_trace(), events);
    }

    #[test]
    fn legacy_player_measure_focus_keeps_tick_and_tempo_behavior() {
        use crate::parser::song_parser::{MeasureHeader, Tempo};
        let song = Arc::new(Song {
            measure_headers: vec![MeasureHeader {
                start: 1920,
                tempo: Tempo {
                    value: 87,
                    name: None,
                },
                ..MeasureHeader::default()
            }],
            ..Song::default()
        });
        let (sender, _rx) = tokio::sync::watch::channel(0);
        let player = AudioPlayer::new_with_tbt_events(
            song.clone(),
            120,
            100,
            None,
            Arc::new(sender),
            vec![],
            2,
        );
        player.focus_measure(0);
        assert_eq!(player.get_current_tick(), 1920);
        assert_eq!(player.player_params.lock().unwrap().adjusted_tempo(), 87);
        let (sender, _rx) = tokio::sync::watch::channel(0);
        let player = AudioPlayer::new(song, 120, 100, None, Arc::new(sender));
        player.focus_measure(0);
        assert_eq!(player.get_current_tick(), 1920);
        assert_eq!(player.player_params.lock().unwrap().adjusted_tempo(), 87);
    }

    #[test]
    fn opening_and_idling_the_output_preserves_the_first_score_sample() {
        let playing = Arc::new(Mutex::new(false));
        let mut next = 1;
        let mut output = transport_output(
            |buf| {
                for sample in buf {
                    *sample = next as f32;
                    next += 1;
                }
            },
            playing.clone(),
            6,
        );
        let mut buf = [f32::NAN; 4];
        output(&mut buf);
        assert_eq!(buf, [0.; 4]);
        *playing.lock().unwrap() = true;
        output(&mut buf);
        assert_eq!(buf, [0., 0., 1., 2.]);
        *playing.lock().unwrap() = false;
        for _ in 0..10 {
            output(&mut buf);
            assert_eq!(buf, [0.; 4]);
        }
        *playing.lock().unwrap() = true;
        output(&mut buf);
        assert_eq!(buf, [3., 4., 5., 6.]);
    }

    #[test]
    fn renders_four_triplet_attacks_at_their_frame_offsets() {
        const RATE: u32 = 48_000;
        let font = Arc::new(SoundFont::new(&mut TIMIDITY_SOUND_FONT.as_ref()).unwrap());
        let notes = [(0, 45), (160, 46), (320, 47), (480, 49)];
        let mut events = Vec::new();
        for (i, &(tick, key)) in notes.iter().enumerate() {
            events.push(MidiEvent::new_note_on(960 + tick, 0, key, 95, 0));
            let end = notes.get(i + 1).map_or(720, |&(next, _)| next);
            events.push(MidiEvent::new_note_off(960 + end, 0, key, 0));
        }
        for speed in [100, 70, 140] {
            let frame_at = |ticks: u32| {
                (u64::from(ticks) * u64::from(RATE) * 60)
                    .div_ceil(960 * 120 * u64::from(speed) / 100) as usize
            };
            let frames = frame_at(800);
            let mut left = vec![0.; frames];
            let mut right = vec![0.; frames];
            let mut reference = AudioPlayer::make_synthesizer(font.clone(), RATE);
            for (i, &(tick, key)) in notes.iter().enumerate() {
                let end = notes.get(i + 1).map_or(720, |&(next, _)| next);
                let range = frame_at(tick)..frame_at(end);
                reference.note_on(0, key, 95);
                reference.render(&mut left[range.clone()], &mut right[range]);
                reference.note_off(0, key);
            }
            reference.render(&mut left[frame_at(720)..], &mut right[frame_at(720)..]);
            for buffer_frames in [256, 4800, 14400] {
                let mut seq = MidiSequencer::new(events.clone());
                seq.set_tick(960);
                let (sender, _rx) = tokio::sync::watch::channel(0);
                let mut render = output_renderer(
                    Arc::new(Mutex::new(seq)),
                    Arc::new(Mutex::new(MidiPlayerParams::new(120, speed, None))),
                    Arc::new(Mutex::new(vec![AudioPlayer::make_synthesizer(
                        font.clone(),
                        RATE,
                    )])),
                    true,
                    Arc::new(sender),
                    RATE,
                    2,
                );
                let mut output = vec![f32::NAN; 2 * frames];
                for buffer in output.chunks_mut(2 * buffer_frames) {
                    render(buffer);
                }
                let mismatch = output
                    .chunks_exact(2)
                    .enumerate()
                    .position(|(i, sample)| sample != [left[i], right[i]]);
                assert_eq!(mismatch, None, "{speed}% in {buffer_frames}-frame buffers");
            }
        }
    }
}
