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
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch::Sender;

/// Default sound font file is embedded in the binary (6MB)
const TIMIDITY_SOUND_FONT: &[u8] = include_bytes!("../../resources/TimGM6mb.sf2");

/// Lock order: the output callback holds the transport gate (`render`) and,
/// while it is open, nests `player_params` -> `sequencer` -> `synthesizers`.
/// Player methods never nest those three: each is released before the next
/// is taken. To change the cursor, tempo and voices together, a method
/// either holds the gate throughout (seek, score replacement) or closes it
/// first (stop), so the callback cannot see a half-made change; voice
/// initialization runs only while the gate is closed.
pub struct AudioPlayer {
    score: PreparedScore,                 // Events, tempo and channel-state indexes
    stream: Option<OutputStream>,         // Audio output stream (not Send/Sync)
    sequencer: Arc<Mutex<MidiSequencer>>, // Need a handle to reset sequencer
    player_params: Arc<Mutex<MidiPlayerParams>>, // Use to communicate play changes to sequencer
    synthesizers: Arc<Mutex<Vec<Synthesizer>>>, // One synth per track for TBT
    keep_ready: bool,
    // No device is opened: set by `set_output_unavailable` or by attaching
    // an offline output. Every open then fails with "audio device not found".
    devices_disabled: bool,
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
    ///
    /// # Panics
    ///
    /// When `sound_font_file` cannot be opened or is not a sound font. Use
    /// [`AudioPlayer::try_from_prepared`] to get the reason as an error.
    pub fn from_prepared(
        score: PreparedScore,
        tempo_percentage: u32,
        sound_font_file: Option<PathBuf>,
        beat_sender: Arc<Sender<u32>>,
    ) -> Self {
        Self::try_from_prepared(score, tempo_percentage, sound_font_file, beat_sender)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// Initialize the player for a score prepared without an audio device.
    /// Returns the reason when `sound_font_file` cannot be opened or is not
    /// a sound font. `None` uses the embedded font.
    pub fn try_from_prepared(
        score: PreparedScore,
        tempo_percentage: u32,
        sound_font_file: Option<PathBuf>,
        beat_sender: Arc<Sender<u32>>,
    ) -> Result<Self, String> {
        let sound_font = Arc::new(load_sound_font(sound_font_file)?);

        // default to no solo track
        let solo_track_id = None;

        // player params
        let player_params = Arc::new(Mutex::new(MidiPlayerParams::new(
            score.first_tempo(),
            tempo_percentage,
            solo_track_id,
        )));

        let midi_sequencer = MidiSequencer::from_shared(score.shared_events());

        let synthesizers = Arc::new(Mutex::new(Vec::new()));
        let sequencer = Arc::new(Mutex::new(midi_sequencer));
        Ok(Self {
            score,
            stream: None,
            keep_ready: false,
            devices_disabled: false,
            sequencer,
            player_params,
            synthesizers,
            sound_font,
            beat_sender,
        })
    }

    /// A voice for an output at `sample_rate`. rustysynth renders only
    /// between 16 and 192 kHz.
    fn make_synthesizer(
        sound_font: Arc<SoundFont>,
        sample_rate: u32,
    ) -> Result<Synthesizer, AudioStreamError> {
        if !(16_000..=192_000).contains(&sample_rate) {
            return Err(AudioStreamError::UnsupportedSampleRate(sample_rate));
        }
        // In range, so the cast is exact.
        #[allow(clippy::cast_possible_wrap)]
        let settings = SynthesizerSettings::new(sample_rate as i32);
        Synthesizer::new(&sound_font, &settings)
            .map_err(|err| AudioStreamError::SynthesizerError(err.to_string()))
    }

    pub fn is_playing(&self) -> bool {
        self.stream.as_ref().is_some_and(|s| s.gate.is_playing())
    }

    /// An output exists and its device reported that it is gone.
    /// Read this before calling [`Self::play`] or [`Self::prepare_output`].
    /// Retrying discards the failed output, even if the new open fails.
    pub fn output_failed(&self) -> bool {
        self.stream.as_ref().is_some_and(|s| s.gate.failed())
    }

    /// The ordered trace currently held by the production sequencer.
    pub fn event_trace(&self) -> Vec<MidiEvent> {
        self.sequencer.lock().unwrap().events().to_vec()
    }

    pub fn solo_track_id(&self) -> Option<usize> {
        self.player_params.lock().unwrap().solo_track_id()
    }

    /// Change one track's Solo switch while retaining the other selections.
    pub fn set_track_soloed(&self, track_id: usize, enabled: bool) {
        self.player_params
            .lock()
            .unwrap()
            .set_track_soloed(track_id, enabled);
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

    /// The score tempo from the cursor on, before the speed percentage. It
    /// equals [`AudioPlayer::tempo`] except on a tempo-change tick the
    /// renderer has not reached yet, where it already gives the new tempo.
    /// Use it to show the tempo at the playhead.
    pub fn tempo_at_cursor(&self) -> u32 {
        let tick = self.sequencer.lock().unwrap().get_tick();
        self.score.tempo_from(tick)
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
        if self.output_failed() {
            self.stream.take();
            self.synthesizers.lock().unwrap().clear();
        }
        if self.stream.is_none() {
            if self.devices_disabled {
                return Err(AudioStreamError::CpalDeviceNotFount);
            }
            self.stream = Some(new_output_stream(self)?);
        }
        Ok(())
    }

    /// Install an output with no device behind it and return the callback
    /// a device would call. It has the same transport gate and renderer as
    /// a device output, no warm-up, and renders `channels` interleaved
    /// channels at `sample_rate`. It replaces any current output, stopped.
    ///
    /// From then on this player never opens a device. After the offline
    /// output fails, opening one fails with "audio device not found" until
    /// another offline output is attached.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)] // the contract's signature
    pub fn attach_offline_output(
        &mut self,
        sample_rate: u32,
        channels: usize,
    ) -> Box<dyn FnMut(&mut [f32]) + Send> {
        self.devices_disabled = true;
        self.stream.take();
        // Voices are built for an output's sample rate.
        self.synthesizers.lock().unwrap().clear();
        let gate = Arc::new(OutputGate::default());
        let callback = output_callback(self, gate.clone(), sample_rate, channels, 0);
        self.stream = Some(OutputStream {
            stream: None,
            sample_rate,
            gate,
        });
        Box::new(callback)
    }

    /// Make every later output open fail with "audio device not found".
    #[doc(hidden)]
    #[allow(clippy::missing_const_for_fn)]
    pub fn set_output_unavailable(&mut self) {
        self.devices_disabled = true;
    }

    /// Report the current output gone, as a device does when it disappears.
    #[doc(hidden)]
    pub fn mark_output_failed(&self) {
        if let Some(output) = &self.stream {
            output.gate.fail();
        }
    }

    pub fn stop(&mut self) {
        if let Some(output) = &self.stream {
            output.gate.pause();
        }
        // Release an idle device. An offline output is never reopened by the
        // player, so it stays.
        if !self.keep_ready && self.stream.as_ref().is_some_and(|s| s.stream.is_some()) {
            self.stream.take();
        }
        self.sequencer.lock().unwrap().reset_ticks();
        self.player_params
            .lock()
            .unwrap()
            .set_tempo(self.score.first_tempo());
        self.synthesizers.lock().unwrap().clear();
    }

    /// Start playback at the cursor, opening the output first if needed.
    /// Returns the reason when no output could be opened or started; the
    /// player is then not playing. Does nothing when already playing.
    pub fn play(&mut self) -> Result<(), String> {
        if let Some(start) = self.prepare_play()? {
            start();
        }
        Ok(())
    }

    /// Open the device and prepare voices while the output renders silence.
    /// Invoke the returned operation to open the render gate, or drop it to
    /// leave playback stopped. An already playing score needs no operation.
    pub fn prepare_play(&mut self) -> Result<Option<impl FnOnce() + '_>, String> {
        if self.is_playing() {
            return Ok(None);
        }
        self.open_output().map_err(|err| err.to_string())?;
        let output = self.stream.as_ref().unwrap();

        // The gate is closed here, so the callback renders silence and
        // touches no other lock while the voices are set up.
        self.initialize_voices_if_needed(output.sample_rate)
            .map_err(|err| err.to_string())?;
        if !self.keep_ready {
            if let Some(stream) = &output.stream {
                stream
                    .play()
                    .map_err(|e| AudioStreamError::StreamPlayError(e.to_string()).to_string())?;
            }
        }
        Ok(Some(|| output.gate.start()))
    }

    /// Hold the score at the cursor. Never opens or reopens an output.
    pub fn pause(&mut self) {
        if let Some(output) = &self.stream {
            if output.gate.pause() && !self.keep_ready {
                if let Some(stream) = &output.stream {
                    if let Err(err) = stream.pause() {
                        log::error!("Failed to pause audio stream: {err}");
                    }
                }
            }
        }
    }

    pub fn toggle_play(&mut self) {
        if self.is_playing() {
            self.pause();
        } else if let Err(err) = self.play() {
            log::error!("Failed to start audio playback: {err}");
        }
    }

    /// Build the voices for a new playback run, if there are none, with
    /// the tempo and channel state at the cursor. Call only while the
    /// transport gate is closed: the cursor must not move in between. On an
    /// error nothing has changed.
    fn initialize_voices_if_needed(&self, sample_rate: u32) -> Result<(), AudioStreamError> {
        if !self.synthesizers.lock().unwrap().is_empty() {
            return Ok(());
        }
        let mut synthesizers = (0..self.score.track_count().unwrap_or(1))
            .map(|_| AudioPlayer::make_synthesizer(self.sound_font.clone(), sample_rate))
            .collect::<Result<Vec<_>, _>>()?;
        // An output can reopen partway through a tick already rendered.
        let through = self.sequencer.lock().unwrap().played_through();
        let (tempo, state) = self.score.state_through(through);
        self.player_params.lock().unwrap().set_tempo(tempo);
        replay_channel_state(&mut synthesizers, state, self.score.track_count().is_some());
        *self.synthesizers.lock().unwrap() = synthesizers;
        Ok(())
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
        // lock below is released before the next is taken (see `AudioPlayer`).
        let _transport = self.stream.as_ref().map(|s| s.gate.render.lock().unwrap());
        self.sequencer.lock().unwrap().set_tick(tick);
        self.restore_cursor_state();
    }

    /// Swap in an edited score without rebuilding the player.
    ///
    /// The cursor stays where it is, clamped to the new score's end, and the
    /// transport, speed, mutes and solo are kept. Already rendered attacks
    /// stay silent, including those on the cursor tick. Held notes are
    /// released and tempo and channel state follow the edited score.
    /// A change between Guitar Pro and TabIt is refused: an open output
    /// routes events by the kind it was opened for.
    pub fn replace_score(&mut self, score: PreparedScore) -> Result<(), String> {
        if score.track_count().is_some() != self.score.track_count().is_some() {
            return Err("score kind changed".to_string());
        }
        let events = score.shared_events();
        // Voices for TabIt tracks the edit added, built before the callback
        // is held off. None exist before the first play.
        let voice_count = score.track_count().unwrap_or(1);
        let (current_count, sample_rate) = {
            let synthesizers = self.synthesizers.lock().unwrap();
            let rate = synthesizers
                .first()
                .map(|s| u32::try_from(s.get_sample_rate()).unwrap());
            (synthesizers.len(), rate)
        };
        // The rate came from a voice that exists, so it is one rustysynth takes.
        let added: Vec<_> = match sample_rate {
            Some(rate) => (current_count..voice_count)
                .map(|_| AudioPlayer::make_synthesizer(self.sound_font.clone(), rate))
                .collect::<Result<_, _>>()
                .map_err(|err| err.to_string())?,
            None => Vec::new(),
        };

        // Removed voices own large buffers. Reserve their destination
        // before the swap and release them after the callback can resume.
        let mut removed = Vec::with_capacity(current_count.saturating_sub(voice_count));
        // Exclude the callback for the whole swap. Each lock below is
        // released before the next is taken (see `AudioPlayer`).
        let transport = self.stream.as_ref().map(|s| s.gate.render.lock().unwrap());
        let previous = std::mem::replace(&mut self.score, score);
        let replaced = self.sequencer.lock().unwrap().replace_shared(events);
        {
            let mut synthesizers = self.synthesizers.lock().unwrap();
            if !synthesizers.is_empty() {
                if synthesizers.len() > voice_count {
                    removed.extend(synthesizers.drain(voice_count..));
                }
                synthesizers.extend(added);
            }
        }
        self.restore_cursor_state();
        // Free the old score once the callback may run again.
        drop(transport);
        drop((previous, replaced, removed));
        Ok(())
    }

    /// Release held notes and restore the state of exactly the ticks the
    /// renderer will skip. The caller excludes the callback.
    fn restore_cursor_state(&self) {
        let through = self.sequencer.lock().unwrap().played_through();
        let (tempo, state) = self.score.state_through(through);
        self.player_params.lock().unwrap().set_tempo(tempo);
        // Ringing notes release naturally; none is struck again.
        let mut synthesizer_guard = self.synthesizers.lock().unwrap();
        for synthesizer in synthesizer_guard.iter_mut() {
            synthesizer.note_off_all(false);
            soft_reset_channels(synthesizer);
        }
        replay_channel_state(
            &mut synthesizer_guard,
            state,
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
    #[error("sample rate {0} Hz is outside the 16000–192000 Hz range")]
    UnsupportedSampleRate(u32),
    #[error("failed to create the synthesizer: {0}")]
    SynthesizerError(String),
}

/// The sound font at `path`, or the embedded one.
fn load_sound_font(path: Option<PathBuf>) -> Result<SoundFont, String> {
    let Some(path) = path else {
        let mut sf2 = TIMIDITY_SOUND_FONT;
        return SoundFont::new(&mut sf2)
            .map_err(|err| format!("failed to read the embedded sound font: {err}"));
    };
    let mut sf2 = File::open(&path)
        .map_err(|err| format!("failed to open sound font {}: {err}", path.display()))?;
    SoundFont::new(&mut sf2)
        .map_err(|err| format!("failed to read sound font {}: {err}", path.display()))
}

/// Each device owns a separate gate. The state is the sole source of
/// truth for both the callback and the player. Failure is terminal and
/// the device error handler never waits for a render. The mutex still
/// serializes cursor/voice changes with any render already in progress.
#[derive(Default)]
struct OutputGate {
    render: Mutex<()>,
    state: AtomicU8,
}

impl OutputGate {
    const PAUSED: u8 = 0;
    const PLAYING: u8 = 1;
    const FAILED: u8 = 2;

    fn is_playing(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::PLAYING
    }

    fn failed(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::FAILED
    }

    fn fail(&self) {
        self.state.store(Self::FAILED, Ordering::Release);
    }

    fn start(&self) {
        // A failure between preparation and start must win.
        let _ = self.state.compare_exchange(
            Self::PAUSED,
            Self::PLAYING,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }

    fn pause(&self) -> bool {
        let _render = self.render.lock().unwrap();
        self.state
            .compare_exchange(
                Self::PLAYING,
                Self::PAUSED,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_ok()
    }
}

struct OutputStream {
    stream: Option<cpal::Stream>, // None for an offline output
    sample_rate: u32,
    gate: Arc<OutputGate>,
}

impl Drop for OutputStream {
    fn drop(&mut self) {
        // Wait out an old callback before a new output can reuse its voices.
        // Release the mutex before CPAL joins the stream thread.
        self.gate.pause();
    }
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
    let gate = Arc::new(OutputGate::default());
    // An immediate Play on a newly opened score may arrive during HDMI wake.
    // Allow half a second of silent output from open, including time already
    // spent with the score stopped. Warm plays have no additional lead-in.
    let warmup_frames = if player.keep_ready {
        sample_rate as usize / 2
    } else {
        0
    };
    let mut render = output_callback(
        player,
        gate.clone(),
        sample_rate,
        channels,
        warmup_frames * channels,
    );
    let failed_callback = gate.clone();
    let err_fn = move |err| {
        if matches!(err, cpal::StreamError::DeviceNotAvailable) {
            failed_callback.fail();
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
        stream: Some(stream),
        sample_rate,
        gate,
    })
}

/// What an output calls for each buffer: the transport gate around the
/// score renderer. Device and offline outputs both use it.
fn output_callback(
    player: &AudioPlayer,
    gate: Arc<OutputGate>,
    sample_rate: u32,
    channels: usize,
    warmup_samples: usize,
) -> impl FnMut(&mut [f32]) + Send + 'static {
    let render = output_renderer(
        player.sequencer.clone(),
        player.player_params.clone(),
        player.synthesizers.clone(),
        player.score.track_count().is_some(),
        player.beat_sender.clone(),
        sample_rate,
        channels,
    );
    transport_output(render, gate, warmup_samples)
}

fn transport_output(
    mut render: impl FnMut(&mut [f32]),
    gate: Arc<OutputGate>,
    mut warmup_samples: usize,
) -> impl FnMut(&mut [f32]) {
    move |output| {
        let _render = gate.render.lock().unwrap();
        let silent_count = warmup_samples.min(output.len());
        let (warmup, ready) = output.split_at_mut(silent_count);
        warmup.fill(0.0);
        warmup_samples -= silent_count;
        if gate.is_playing() {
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

    fn open_gate() -> Arc<OutputGate> {
        let gate = Arc::new(OutputGate::default());
        gate.start();
        gate
    }

    // Drive the same frame clock and gate as an output device.
    fn test_renderer(player: &AudioPlayer) -> impl FnMut(usize) {
        let mut callback = output_callback(player, open_gate(), RATE, 1, 0);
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
    fn the_tempo_at_the_cursor_counts_a_change_on_the_cursor_tick() {
        let mut p = player(tempo_score(), 100);
        assert_eq!(p.tempo_at_cursor(), 160);
        p.seek_to_tick(16_320);
        assert_eq!((p.tempo(), p.tempo_at_cursor()), (160, 245));
        p.seek_to_tick(16_319);
        assert_eq!((p.tempo(), p.tempo_at_cursor()), (160, 160));
        p.seek_to_tick(17_500);
        assert_eq!((p.tempo(), p.tempo_at_cursor()), (172, 172));
        p.stop();
        assert_eq!(p.tempo_at_cursor(), 160);
    }

    #[test]
    fn a_seek_onto_a_change_tick_fires_that_change_once() {
        let mut p = player(tempo_score(), 100);
        p.seek_to_tick(16_320);
        assert_eq!(p.tempo(), 160);
        p.initialize_voices_if_needed(RATE).unwrap();
        let mut render = test_renderer(&p);
        render(1);
        assert_eq!(p.tempo(), 245);
        // The cursor is still on the change tick. Fired a second time, the
        // change would overwrite this tempo.
        p.player_params.lock().unwrap().set_tempo(99);
        render(1);
        assert_eq!(p.get_current_tick(), 16_320);
        assert_eq!(p.tempo(), 99);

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
            p.initialize_voices_if_needed(RATE).unwrap();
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
                let mut fresh = AudioPlayer::make_synthesizer(font.clone(), RATE).unwrap();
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
        const CURSOR: u32 = 6_000;
        let mut events = channel_state_events(0);
        events.push(MidiEvent::new_tempo_change(3_000, 245));
        events.sort_by_key(|event| event.tick);
        let score = PreparedScore::new(events, None, 160, None);
        let mut p = player(score.clone(), 100);
        p.seek_to_tick(CURSOR);
        // A stale tempo from earlier playback must not survive new voices.
        p.player_params.lock().unwrap().set_tempo(99);
        p.initialize_voices_if_needed(RATE).unwrap();
        assert_eq!(p.tempo(), 245);
        assert_eq!(p.synthesizers.lock().unwrap().len(), 1);

        // The voice sounds as a fresh one given the channel state before the
        // cursor, which differs from a voice with none.
        let font = default_font();
        let mut expected = AudioPlayer::make_synthesizer(font.clone(), RATE).unwrap();
        replay_channel_state(
            std::slice::from_mut(&mut expected),
            score.state_before(CURSOR),
            false,
        );
        let expected = probe(&mut expected);
        let bare = probe(&mut AudioPlayer::make_synthesizer(font, RATE).unwrap());
        assert!(expected != bare);
        assert!(probe(&mut p.synthesizers.lock().unwrap()[0]) == expected);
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
        let gate = Arc::new(OutputGate::default());
        let mut next = 1;
        let mut output = transport_output(
            |buf| {
                for sample in buf {
                    *sample = next as f32;
                    next += 1;
                }
            },
            gate.clone(),
            6,
        );
        let mut buf = [f32::NAN; 4];
        output(&mut buf);
        assert_eq!(buf, [0.; 4]);
        gate.start();
        output(&mut buf);
        assert_eq!(buf, [0., 0., 1., 2.]);
        gate.pause();
        for _ in 0..10 {
            output(&mut buf);
            assert_eq!(buf, [0.; 4]);
        }
        gate.start();
        output(&mut buf);
        assert_eq!(buf, [3., 4., 5., 6.]);
    }

    type Output = Box<dyn FnMut(&mut [f32]) + Send>;

    fn default_font() -> Arc<SoundFont> {
        let mut sf2 = TIMIDITY_SOUND_FONT;
        Arc::new(SoundFont::new(&mut sf2).unwrap())
    }

    const STEREO: usize = 2;

    /// A player at `speed` percent with an offline stereo output.
    fn offline_player(score: PreparedScore, speed: u32) -> (AudioPlayer, Output) {
        let mut p = player(score, speed);
        let output = p.attach_offline_output(RATE, STEREO);
        (p, output)
    }

    /// Drive `output` for `frames` stereo frames in 480-frame buffers and
    /// return what it wrote.
    fn render_frames(output: &mut Output, frames: usize) -> Vec<f32> {
        let mut samples = vec![f32::NAN; frames * STEREO];
        for buffer in samples.chunks_mut(480 * STEREO) {
            output(buffer);
        }
        samples
    }

    fn render_seconds(output: &mut Output, seconds: f32) -> Vec<f32> {
        render_frames(output, (seconds * RATE as f32) as usize)
    }

    fn render_past(p: &AudioPlayer, output: &mut Output, tick: u32) -> Vec<f32> {
        let mut samples = Vec::new();
        while p.get_current_tick() <= tick {
            samples.extend(render_frames(output, 480));
        }
        samples
    }

    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0., |peak, sample| peak.max(sample.abs()))
    }

    /// The final half second of `samples`, a stereo render.
    fn last_half_second(samples: &[f32]) -> &[f32] {
        &samples[samples.len() - RATE as usize / 2 * STEREO..]
    }

    /// Short notes every 480 ticks from 960 to `end` on each of `tracks`
    /// TabIt tracks, one channel per track.
    fn note_grid(tracks: usize, end: u32) -> Vec<MidiEvent> {
        let mut events = Vec::new();
        for track in 0..tracks {
            events.push(MidiEvent::new_midi_message(
                1,
                track,
                track as i32,
                0xC0,
                0,
                0,
            ));
            for tick in (960..=end).step_by(480) {
                let key = 48 + track as i32 * 12;
                events.push(MidiEvent::new_note_on(tick, track, key, 95, track as i32));
                events.push(MidiEvent::new_note_off(
                    tick + 240,
                    track,
                    key,
                    track as i32,
                ));
            }
        }
        events.sort_by_key(|event| event.tick);
        events
    }

    #[test]
    fn additive_solos_render_the_selected_tracks_even_when_muted() {
        let score = PreparedScore::from_tbt_events(note_grid(3, 9_600), 3, 160);
        let mix = |mutes: &[usize], solos: &[(usize, bool)]| {
            let (mut player, mut output) = offline_player(score.clone(), 100);
            for &track in mutes {
                player.set_track_muted(track, true);
            }
            for &(track, enabled) in solos {
                player.set_track_soloed(track, enabled);
            }
            player.seek_to_tick(960);
            player.play().unwrap();
            render_frames(&mut output, 4_800)
        };
        // Compare actual PCM to ordinary mute-only mixes of the same score.
        let pair = mix(&[2], &[]);
        let first = mix(&[1, 2], &[]);
        let second = mix(&[0, 2], &[]);
        assert!(pair != first && pair != second && pair != mix(&[], &[]));
        assert!(mix(&[1], &[(0, true), (1, true)]) == pair);
        assert!(mix(&[1], &[(0, true), (1, true), (0, false)]) == second);
        assert!(mix(&[1], &[(0, true), (1, true), (0, false), (1, false)]) == mix(&[1], &[]));
    }

    #[test]
    fn replacing_the_score_keeps_transport_and_mixer_state() {
        let (mut p, mut output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(2, 9_600), 2, 160),
            70,
        );
        p.set_track_muted(1, true);
        p.toggle_solo_mode(0);
        p.play().unwrap();
        render_past(&p, &mut output, 2_000);

        let tick = p.get_current_tick();
        let mut edited = note_grid(2, 9_600);
        edited.push(MidiEvent::new_note_on(6_000, 0, 70, 95, 0));
        edited.push(MidiEvent::new_note_off(6_100, 0, 70, 0));
        edited.sort_by_key(|event| event.tick);
        let edited = PreparedScore::from_tbt_events(edited, 2, 160);
        p.replace_score(edited.clone()).unwrap();

        assert!(p.is_playing());
        assert_eq!(p.get_current_tick(), tick);
        assert_eq!(p.adjusted_tempo(), 112);
        assert!(p.is_track_muted(1));
        assert_eq!(p.solo_track_id(), Some(0));
        assert_eq!(p.event_trace(), edited.events());
        // The output keeps playing the edited score.
        render_frames(&mut output, 480);
        assert!(p.get_current_tick() > tick);
    }

    #[test]
    fn a_held_note_is_released_when_the_score_is_replaced() {
        // A church organ sustains for as long as the key is held.
        let organ = MidiEvent::new_midi_message(1, 0, 0, 0xC0, 19, 0);
        let note_on = MidiEvent::new_note_on(960, 0, 60, 100, 0);
        let score = PreparedScore::from_tbt_events(
            vec![
                organ.clone(),
                note_on.clone(),
                MidiEvent::new_note_off(200_000, 0, 60, 0),
            ],
            1,
            160,
        );
        let (mut p, mut output) = offline_player(score, 100);
        p.play().unwrap();
        let held = render_past(&p, &mut output, 2_000);
        assert!(peak(&held[held.len() - 960..]) > 1e-2, "the note sounds");

        let edited = PreparedScore::from_tbt_events(vec![organ, note_on], 1, 160);
        p.replace_score(edited).unwrap();
        let after = render_seconds(&mut output, 5.);
        assert!(peak(last_half_second(&after)) < 1e-4);
    }

    #[test]
    fn replacing_with_a_shorter_score_clamps_the_position() {
        let (mut p, mut output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(1, 60_000), 1, 160),
            100,
        );
        p.play().unwrap();
        render_frames(&mut output, 4_800);
        p.seek_to_tick(50_000);
        let mut shorter = note_grid(1, 9_120);
        shorter.push(MidiEvent::new_midi_message(9_600, 0, 0, 0xB0, 7, 100));
        let shorter = PreparedScore::from_tbt_events(shorter, 1, 160);
        assert_eq!(shorter.end_tick(), 9_600);
        p.replace_score(shorter).unwrap();
        assert_eq!(p.get_current_tick(), 9_600);
        assert!(p.is_playing());
        render_frames(&mut output, 4_800);
        p.pause();
        assert!(!p.is_playing());
        p.stop();
        assert_eq!(p.get_current_tick(), 0);
        assert!(!p.is_playing());
    }

    #[test]
    fn replacing_changes_the_track_count() {
        let programs = |tracks: usize| {
            (0..tracks)
                .map(|track| MidiEvent::new_midi_message(1, track, track as i32, 0xC0, 0, 0))
                .collect::<Vec<_>>()
        };
        let (mut p, mut output) =
            offline_player(PreparedScore::from_tbt_events(programs(2), 2, 160), 100);
        p.play().unwrap();
        let before = render_past(&p, &mut output, 1_000);
        assert_eq!(peak(&before), 0.);

        let mut edited = programs(3);
        edited.push(MidiEvent::new_note_on(3_000, 2, 60, 100, 2));
        edited.push(MidiEvent::new_note_off(8_000, 2, 60, 2));
        p.replace_score(PreparedScore::from_tbt_events(edited, 3, 160))
            .unwrap();
        assert_eq!(p.synthesizers.lock().unwrap().len(), 3);
        let after = render_seconds(&mut output, 2.);
        assert!(peak(&after) > 1e-2, "track 2 plays its note");
    }

    #[test]
    fn replacing_installs_the_new_tempo_and_channel_state_at_the_cursor() {
        let font = default_font();
        let original = PreparedScore::from_tbt_events(channel_state_events(0), 1, 160);
        let (mut p, mut output) = offline_player(original, 100);
        p.play().unwrap();
        // rustysynth renders in 64-frame blocks. End on a block boundary so
        // the probe starts its notes where a fresh synth does.
        let mut frames = render_past(&p, &mut output, 6_000).len() / STEREO;
        #[allow(clippy::manual_is_multiple_of)] // Rust 1.75 compatibility
        if frames % 64 != 0 {
            frames += render_frames(&mut output, 480).len() / STEREO;
        }

        let mut edited = channel_state_events(0);
        edited.push(MidiEvent::new_tempo_change(5_500, 200));
        edited.push(MidiEvent::new_midi_message(5_500, 0, 0, 0xC0, 73, 0));
        edited.push(MidiEvent::new_midi_message(5_500, 0, 0, 0xB0, 7, 60));
        edited.push(MidiEvent::new_midi_message(5_500, 0, 9, 0xB0, 10, 127));
        let edited = PreparedScore::from_tbt_events(edited, 1, 160);
        let tick = p.get_current_tick();
        p.replace_score(edited.clone()).unwrap();
        assert_eq!(p.tempo(), 200);

        // The chorus LFO advances with every rendered block; silence leaves
        // nothing else behind.
        let mut fresh = AudioPlayer::make_synthesizer(font, RATE).unwrap();
        let (mut left, mut right) = (vec![0.; frames], vec![0.; frames]);
        fresh.render(&mut left, &mut right);
        replay_channel_state(
            std::slice::from_mut(&mut fresh),
            edited.state_before(tick),
            false,
        );
        let mut synths = p.synthesizers.lock().unwrap();
        let (replaced, fresh) = (probe(&mut synths[0]), probe(&mut fresh));
        let mismatch = replaced.iter().zip(&fresh).position(|(a, b)| a != b);
        assert_eq!(mismatch, None);
    }

    #[test]
    fn replacing_reduces_the_track_count() {
        let program = |track: usize, number| {
            MidiEvent::new_midi_message(1, track, track as i32, 0xC0, number, 0)
        };
        // Track 2 holds an organ note through the swap; track 0 plays later.
        let mut original = vec![program(0, 0), program(1, 0), program(2, 19)];
        original.push(MidiEvent::new_note_on(960, 2, 60, 100, 2));
        original.push(MidiEvent::new_note_off(50_000, 2, 60, 2));
        let original = PreparedScore::from_tbt_events(original, 3, 160);
        let (mut p, mut output) = offline_player(original, 100);
        p.play().unwrap();
        let held = render_past(&p, &mut output, 2_000);
        assert!(peak(&held[held.len() - 960..]) > 1e-2, "track 2 sounds");

        let edited = PreparedScore::from_tbt_events(
            vec![
                program(0, 0),
                program(1, 0),
                MidiEvent::new_note_on(3_000, 0, 60, 100, 0),
                MidiEvent::new_note_off(3_400, 0, 60, 0),
            ],
            2,
            160,
        );
        let tick = p.get_current_tick();
        p.replace_score(edited.clone()).unwrap();
        assert_eq!(p.event_trace(), edited.events());
        assert_eq!(p.synthesizers.lock().unwrap().len(), 2);
        assert!(p.is_playing());
        let after = render_seconds(&mut output, 2.);
        assert!(p.get_current_tick() > tick);
        assert!(peak(&after) > 1e-2, "track 0 plays its note");
    }

    #[test]
    fn player_and_sequencer_share_one_event_trace_across_gp_swaps() {
        use crate::{parse_gp_data, MidiBuilder};
        let load = |path: &str| {
            let bytes = std::fs::read(path).unwrap();
            let song = Arc::new(parse_gp_data(&bytes).unwrap());
            let expected = MidiBuilder::new().build_for_song(&song);
            let score = PreparedScore::from_song(song.clone());
            assert_eq!(
                (score.first_tempo(), score.track_count()),
                (song.tempo.value, None)
            );
            assert!(score.events() == expected.as_slice());
            score
        };
        let first = load("test-files/canon_rock.gp4");
        let second = load("test-files/Meshuggah - Bleed.gp5");
        let (mut p, mut output) = offline_player(first.clone(), 100);
        let shared = |p: &AudioPlayer, score: &PreparedScore| {
            let seq = p.sequencer.lock().unwrap();
            assert!(std::ptr::eq(score.events(), p.score.events()));
            assert!(std::ptr::eq(score.events(), seq.events()));
        };
        shared(&p, &first);
        p.play().unwrap();
        render_frames(&mut output, 4_800);
        let tick = p.get_current_tick();
        assert!(tick > 0);
        p.replace_score(second.clone()).unwrap();
        shared(&p, &second);
        assert_eq!(p.get_current_tick(), tick);
        assert!(p.is_playing());
        render_frames(&mut output, 4_800);
        assert!(p.get_current_tick() > tick);
        assert_eq!(p.synthesizers.lock().unwrap().len(), 1);
    }

    #[test]
    fn replacing_across_score_kinds_is_refused() {
        let gp_events = vec![
            MidiEvent::new_note_on(960, 0, 60, 100, 0),
            MidiEvent::new_note_off(1_920, 0, 60, 0),
        ];
        let tabit = PreparedScore::from_tbt_events(note_grid(1, 1_920), 1, 120);
        let gp = PreparedScore::new(gp_events.clone(), None, 120, None);

        let mut p = player(gp.clone(), 100);
        let err = p.replace_score(tabit.clone()).unwrap_err();
        assert!(err.contains("score kind changed"), "{err}");
        assert_eq!(p.event_trace(), gp_events);

        let mut p = player(tabit.clone(), 100);
        assert!(p.replace_score(gp).is_err());
        assert_eq!(p.event_trace(), tabit.events());
    }

    #[test]
    fn replacing_the_score_in_every_transport_state() {
        let score = || PreparedScore::from_tbt_events(note_grid(2, 9_600), 2, 160);
        // Never played: nothing to restore, first play builds from the new score.
        let (mut p, mut output) = offline_player(score(), 100);
        p.seek_to_tick(3_000);
        p.replace_score(score()).unwrap();
        assert_eq!(p.get_current_tick(), 3_000);
        assert!(p.synthesizers.lock().unwrap().is_empty());
        p.play().unwrap();
        assert_eq!(p.synthesizers.lock().unwrap().len(), 2);
        render_frames(&mut output, 480);
        // Paused.
        p.pause();
        let tick = p.get_current_tick();
        p.replace_score(score()).unwrap();
        assert!(!p.is_playing());
        assert_eq!(p.get_current_tick(), tick);
        // Stopped.
        p.stop();
        p.replace_score(score()).unwrap();
        assert_eq!(p.get_current_tick(), 0);
        assert!(!p.is_playing());
        // After the output failed.
        p.play().unwrap();
        render_frames(&mut output, 480);
        p.mark_output_failed();
        p.replace_score(score()).unwrap();
        assert!(p.output_failed());
        assert!(!p.is_playing());
    }

    #[test]
    fn prepared_play_renders_only_after_start() {
        let (mut p, mut output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(1, 9_600), 1, 160),
            100,
        );
        {
            let _pending = p.prepare_play().unwrap().unwrap();
            assert!(render_frames(&mut output, 4_800).iter().all(|&s| s == 0.0));
        }
        assert!(!p.is_playing());
        assert_eq!(p.get_current_tick(), 0);
        p.prepare_play().unwrap().unwrap()();
        assert!(peak(&render_seconds(&mut output, 0.5)) > 1e-2);
        assert!(p.prepare_play().unwrap().is_none());
    }

    #[test]
    fn play_reports_an_unavailable_output_and_stays_stopped() {
        let mut p = player(tempo_score(), 100);
        p.set_output_unavailable();
        assert!(p.play().unwrap_err().contains("audio device not found"));
        assert!(!p.is_playing());
    }

    #[test]
    fn a_device_error_between_preparation_and_start_cannot_reopen_the_gate() {
        let (mut p, mut output) = offline_player(tempo_score(), 100);
        let gate = p.stream.as_ref().unwrap().gate.clone();
        let start = p.prepare_play().unwrap().unwrap();
        gate.fail();
        start();
        assert!(p.output_failed() && !p.is_playing());
        assert!(render_frames(&mut output, 1_024).iter().all(|&s| s == 0.0));
        assert_eq!(p.get_current_tick(), 0);
        p.pause();
        assert!(p.output_failed());
    }

    #[test]
    fn a_lost_output_is_reported_until_a_reopen_attempt() {
        let (mut p, mut output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(1, 9_600), 1, 160),
            100,
        );
        // An offline output is already open.
        p.prepare_output().unwrap();
        assert!(!p.output_failed());
        p.play().unwrap();
        assert!(p.is_playing());
        render_frames(&mut output, 4_800);

        p.mark_output_failed();
        assert!(p.output_failed());
        assert!(!p.is_playing());
        p.pause();
        assert!(p.output_failed());
        // A player with an offline output never falls back to a device.
        let err = p.play().unwrap_err();
        assert!(err.contains("audio device not found"), "{err}");
        assert!(!p.is_playing());
        assert!(p.stream.is_none());
        assert!(!p.output_failed());

        let mut output = p.attach_offline_output(RATE, STEREO);
        assert!(!p.output_failed());
        p.play().unwrap();
        assert!(p.is_playing());
        assert!(peak(&render_seconds(&mut output, 0.5)) > 1e-2);
    }

    #[test]
    fn play_refuses_an_output_rate_the_synthesizer_cannot_use() {
        for rate in [8_000, 384_000] {
            let mut p = player(
                PreparedScore::from_tbt_events(note_grid(2, 9_600), 2, 160),
                100,
            );
            let _output = p.attach_offline_output(rate, STEREO);
            let err = p.play().unwrap_err();
            assert!(
                err.contains(&format!(
                    "sample rate {rate} Hz is outside the 16000–192000 Hz range"
                )),
                "{err}"
            );
            assert!(!p.is_playing());
            assert!(p.synthesizers.lock().unwrap().is_empty());

            // The same player plays once an output it can use is attached.
            let mut output = p.attach_offline_output(RATE, STEREO);
            p.play().unwrap();
            assert!(peak(&render_seconds(&mut output, 0.5)) > 1e-2);
        }
    }

    #[test]
    fn try_from_prepared_reports_a_sound_font_it_cannot_use() {
        let (sender, _rx) = tokio::sync::watch::channel(0);
        let sender = Arc::new(sender);
        let dir = std::env::temp_dir().join(format!("ruxguitar-sf2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.sf2");
        let garbage = dir.join("garbage.sf2");
        std::fs::write(&garbage, b"not a sound font").unwrap();
        for path in [missing, garbage] {
            let result = AudioPlayer::try_from_prepared(
                tempo_score(),
                100,
                Some(path.clone()),
                sender.clone(),
            );
            let err = result.err().expect("a bad sound font is an error");
            assert!(err.contains(&path.display().to_string()), "{err}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        // The embedded font still loads.
        assert!(AudioPlayer::try_from_prepared(tempo_score(), 100, None, sender).is_ok());
    }

    #[test]
    fn pause_with_no_player_output_leaves_it_absent() {
        let mut p = player(tempo_score(), 100);
        p.set_output_unavailable();
        p.pause();
        assert!(!p.is_playing());
        assert!(!p.output_failed());
        assert!(p.stream.is_none());
    }

    #[test]
    fn starting_after_a_seek_restores_the_channel_state_at_the_cursor() {
        const CURSOR: u32 = 6_000;
        let font = default_font();
        let mut tabit_events = channel_state_events(1);
        tabit_events.insert(0, MidiEvent::new_midi_message(1, 0, 0, 0xC0, 10, 0));
        let scores = [
            PreparedScore::new(channel_state_events(0), None, 120, None),
            PreparedScore::from_tbt_events(tabit_events, 2, 120),
        ];
        for score in scores {
            let track_isolated = score.track_count().is_some();
            let (mut p, _output) = offline_player(score.clone(), 100);
            p.seek_to_tick(CURSOR);
            p.play().unwrap();

            let mut synths = p.synthesizers.lock().unwrap();
            assert_eq!(synths.len(), score.track_count().unwrap_or(1));
            for (index, started) in synths.iter_mut().enumerate() {
                let mut fresh = AudioPlayer::make_synthesizer(font.clone(), RATE).unwrap();
                let state = score.state_before(CURSOR);
                let own = state
                    .iter()
                    .filter(|event| synth_index(event, track_isolated) == index)
                    .cloned()
                    .collect::<Vec<_>>();
                replay_channel_state(std::slice::from_mut(&mut fresh), &own, false);
                let (started, fresh) = (probe(started), probe(&mut fresh));
                assert!(fresh.iter().any(|&sample| sample != 0.));
                let mismatch = started.iter().zip(&fresh).position(|(a, b)| a != b);
                assert_eq!(
                    mismatch, None,
                    "synth {index}, track isolated: {track_isolated}"
                );
            }
        }
    }

    /// Tempo 160, 245 from tick 16,320, a note every 240 ticks to 17,280.
    fn loop_score() -> PreparedScore {
        let mut events = vec![MidiEvent::new_tempo_change(16_320, 245)];
        for tick in (0..=17_280).step_by(240) {
            events.push(MidiEvent::new_note_on(tick, 0, 60, 95, 0));
            events.push(MidiEvent::new_note_off(tick + 120, 0, 60, 0));
        }
        events.sort_by_key(|event| event.tick);
        PreparedScore::from_tbt_events(events, 1, 160)
    }

    #[test]
    fn a_seek_releases_a_held_note() {
        // A church organ note held across B, released only after it; the
        // region from A has no event for its key within the render below.
        const A: u32 = 1_000;
        const B: u32 = 5_000;
        let score = PreparedScore::from_tbt_events(
            vec![
                MidiEvent::new_midi_message(1, 0, 0, 0xC0, 19, 0),
                MidiEvent::new_note_on(4_000, 0, 72, 100, 0),
                MidiEvent::new_note_off(8_000, 0, 72, 0),
            ],
            1,
            30,
        );
        let (mut p, mut output) = offline_player(score, 100);
        p.seek_to_tick(3_000);
        p.play().unwrap();
        let held = render_past(&p, &mut output, B);
        assert!(peak(&held[held.len() - 960..]) > 1e-2, "the note sounds");

        p.seek_to_tick(A);
        // 5 s at 30 BPM is 2,400 ticks: the cursor stays before 4,000.
        let after = render_seconds(&mut output, 5.);
        assert!(p.get_current_tick() < 4_000);
        assert!(peak(last_half_second(&after)) < 1e-4);
    }

    /// Loops A..B across a tempo change at each speed. Only the tempo is
    /// asserted: every note here is short and the score's own note-offs
    /// release it, so voice release on a seek is `a_seek_releases_a_held_note`.
    #[test]
    fn a_seek_driven_loop_keeps_the_tempo_at_every_wrap() {
        const A: u32 = 15_840;
        const B: u32 = 17_280;
        for speed in [50, 100, 150] {
            let (mut p, mut output) = offline_player(loop_score(), speed);
            p.seek_to_tick(A);
            p.play().unwrap();
            let mut wraps = 0;
            for _ in 0..(60 * RATE / 480) {
                render_frames(&mut output, 480);
                let tick = p.get_current_tick();
                let expected = if tick > 16_320 { 245 } else { 160 };
                assert_eq!(p.tempo(), expected, "{speed}% at tick {tick}");
                if tick >= B {
                    p.seek_to_tick(A);
                    assert_eq!(p.tempo(), 160, "{speed}% after a wrap");
                    wraps += 1;
                }
            }
            assert!(wraps > 10, "{speed}%: {wraps} wraps");

            // The loop ends quiet. Render the voices themselves: the player's
            // own gate is closed. The run plays on to the score's note-offs.
            p.pause();
            let mut tail = output_callback(&p, open_gate(), RATE, 1, 0);
            let mut samples = vec![f32::NAN; 5 * RATE as usize];
            for buffer in samples.chunks_mut(480) {
                tail(buffer);
            }
            assert!(
                peak(&samples[samples.len() - RATE as usize / 2..]) < 1e-4,
                "{speed}%"
            );
        }
    }

    /// Seek restore cost on a dense Guitar Pro score. Run with
    /// `cargo test --release measure_seek_restore -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement, run on demand in release"]
    fn measure_seek_restore_on_a_dense_score() {
        use crate::parser::song_parser_tests::parse_gp_file;
        let song = parse_gp_file("test-files/Meshuggah - Bleed.gp5").unwrap();
        let score = PreparedScore::from_song(Arc::new(song));
        let end = score.end_tick();
        println!(
            "events: {}, state_before(u32::MAX): {}, end tick: {end}",
            score.events().len(),
            score.state_before(u32::MAX).len()
        );
        let mut p = player(score, 100);
        p.initialize_voices_if_needed(RATE).unwrap();
        let mut times = (0..20)
            .map(|_| {
                let start = std::time::Instant::now();
                p.seek_to_tick(end);
                start.elapsed()
            })
            .collect::<Vec<_>>();
        times.sort();
        println!(
            "seek to the last tick: median {:?}, min {:?}, max {:?}",
            (times[9] + times[10]) / 2,
            times[0],
            times[19]
        );
    }

    #[test]
    fn renders_four_triplet_attacks_at_their_frame_offsets() {
        const RATE: u32 = 48_000;
        let font = default_font();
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
            let mut reference = AudioPlayer::make_synthesizer(font.clone(), RATE).unwrap();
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
                    )
                    .unwrap()])),
                    true,
                    Arc::new(sender),
                    RATE,
                    2,
                );
                let mut output = vec![f32::NAN; 2 * frames];
                for buffer in output.chunks_mut(2 * buffer_frames) {
                    render(buffer);
                }
                let mismatch = (0..frames)
                    .find(|&i| output[2 * i] != left[i] || output[2 * i + 1] != right[i]);
                assert_eq!(mismatch, None, "{speed}% in {buffer_frames}-frame buffers");
            }
        }
    }

    #[test]
    fn replacing_the_score_does_not_strike_again_a_note_delivered_at_the_cursor() {
        // A church organ sustains for as long as the key is held.
        let organ = MidiEvent::new_midi_message(1, 0, 0, 0xC0, 19, 0);
        let score = PreparedScore::from_tbt_events(
            vec![
                organ,
                MidiEvent::new_note_on(960, 0, 60, 100, 0),
                MidiEvent::new_note_off(200_000, 0, 60, 0),
            ],
            1,
            160,
        );
        let (mut p, mut output) = offline_player(score.clone(), 100);
        p.seek_to_tick(960);
        p.play().unwrap();
        // Eight frames deliver the note at 960 and move the cursor less
        // than one tick (160 BPM at 48 kHz: 0.43 tick).
        render_frames(&mut output, 8);
        assert_eq!(p.get_current_tick(), 960);

        // The replacement releases the held note. Struck again, the organ
        // would still sound five seconds later.
        p.replace_score(score).unwrap();
        let after = render_seconds(&mut output, 5.);
        assert!(peak(last_half_second(&after)) < 1e-4);
    }

    #[test]
    fn replacing_the_score_keeps_the_changes_delivered_at_the_cursor() {
        let score = PreparedScore::from_tbt_events(
            vec![
                MidiEvent::new_tempo_change(960, 200),
                MidiEvent::new_midi_message(960, 0, 0, 0xC0, 19, 0),
                MidiEvent::new_note_off(9_600, 0, 60, 0),
            ],
            1,
            160,
        );
        let (mut p, mut output) = offline_player(score.clone(), 100);
        p.seek_to_tick(960);
        assert_eq!(p.tempo(), 160);
        p.play().unwrap();
        render_frames(&mut output, 8);
        assert_eq!(p.get_current_tick(), 960);
        assert_eq!(p.tempo(), 200);

        p.replace_score(score).unwrap();
        assert_eq!(p.tempo(), 200);
        // The organ program set at 960 is still in effect: a note struck
        // now sustains.
        p.synthesizers.lock().unwrap()[0].note_on(0, 60, 100);
        let after = render_seconds(&mut output, 2.);
        assert!(peak(last_half_second(&after)) > 1e-2);
    }

    #[test]
    fn a_lost_output_closes_the_transport_gate() {
        let (mut p, mut output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(1, 9_600), 1, 160),
            100,
        );
        p.play().unwrap();
        assert!(peak(&render_seconds(&mut output, 1.)) > 1e-2);

        p.mark_output_failed();
        let tick = p.get_current_tick();
        // An output that still calls back after its failure renders
        // silence and does not move the cursor.
        let after = render_frames(&mut output, 48_000);
        assert!(after.iter().all(|&s| s == 0.0));
        assert_eq!(p.get_current_tick(), tick);
        assert!(!p.stream.as_ref().unwrap().gate.is_playing());
        assert!(!p.is_playing());
        assert!(p.output_failed());

        // Pause keeps the cursor and the report; a new output plays on
        // from the cursor.
        p.pause();
        assert!(p.output_failed());
        assert_eq!(p.get_current_tick(), tick);
        let mut output = p.attach_offline_output(RATE, STEREO);
        p.play().unwrap();
        assert!(p.is_playing());
        render_frames(&mut output, 480);
        assert!(p.get_current_tick() > tick);
    }

    #[test]
    fn pause_never_opens_an_output() {
        let mut p = player(tempo_score(), 100);
        p.pause();
        assert!(!p.is_playing());
        assert!(!p.output_failed());
        assert!(p.stream.is_none());

        // Nor reopens a failed one: that would replace the failed output
        // (here with none, as an offline player opens no device).
        let (mut p, _output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(1, 9_600), 1, 160),
            100,
        );
        p.play().unwrap();
        p.mark_output_failed();
        p.pause();
        assert!(!p.is_playing());
        assert!(p.stream.is_some());
        assert!(p.output_failed());
    }

    #[test]
    fn a_lost_output_is_reported_until_one_is_opened_again() {
        let (mut p, mut output) = offline_player(
            PreparedScore::from_tbt_events(note_grid(1, 9_600), 1, 160),
            100,
        );
        // An offline output is already open.
        p.prepare_output().unwrap();
        assert!(!p.output_failed());
        p.play().unwrap();
        assert!(p.is_playing());
        render_frames(&mut output, 4_800);

        p.mark_output_failed();
        assert!(p.output_failed());
        assert!(!p.is_playing());
        p.pause();
        assert!(p.output_failed());
        // Nothing but opening an output clears the report.
        p.seek_to_tick(2_000);
        assert!(p.output_failed());
        p.replace_score(PreparedScore::from_tbt_events(note_grid(1, 9_600), 1, 160))
            .unwrap();
        assert!(p.output_failed());
        p.stop();
        assert!(p.output_failed());
        // A player with an offline output never falls back to a device.
        let err = p.play().unwrap_err();
        assert!(err.contains("audio device not found"), "{err}");
        assert!(!p.is_playing());
        assert!(p.stream.is_none());

        let mut output = p.attach_offline_output(RATE, STEREO);
        assert!(!p.output_failed());
        p.play().unwrap();
        assert!(p.is_playing());
        assert!(peak(&render_seconds(&mut output, 0.5)) > 1e-2);
    }

    #[test]
    fn new_voices_keep_the_changes_delivered_at_the_cursor() {
        let score = PreparedScore::from_tbt_events(
            vec![
                MidiEvent::new_tempo_change(960, 200),
                MidiEvent::new_midi_message(960, 0, 0, 0xC0, 19, 0),
                MidiEvent::new_note_off(9_600, 0, 60, 0),
            ],
            1,
            160,
        );
        let (mut p, mut output) = offline_player(score, 100);
        p.seek_to_tick(960);
        p.play().unwrap();
        render_frames(&mut output, 8);
        assert_eq!(p.get_current_tick(), 960);
        assert_eq!(p.tempo(), 200);

        // The output is lost; a new one builds new voices at the cursor.
        p.mark_output_failed();
        let mut output = p.attach_offline_output(RATE, STEREO);
        p.play().unwrap();
        assert_eq!(p.get_current_tick(), 960);
        assert_eq!(p.tempo(), 200, "tempo after rebuilding voices");
        // The organ program set at 960 is still in effect.
        p.synthesizers.lock().unwrap()[0].note_on(0, 60, 100);
        let after = render_seconds(&mut output, 2.);
        assert!(peak(last_half_second(&after)) > 1e-2, "organ program kept");
    }
}
