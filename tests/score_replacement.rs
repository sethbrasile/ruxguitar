use ruxguitar::{MidiEvent, MidiSequencer};

#[test]
fn a_swap_distinguishes_an_exact_seek_from_an_already_played_tick() {
    let events = vec![
        MidiEvent::new_note_on(960, 0, 60, 95, 0),
        MidiEvent::new_note_on(960, 0, 64, 95, 0),
        MidiEvent::new_note_off(1440, 0, 60, 0),
    ];
    let mut seq = MidiSequencer::new(events.clone());
    seq.set_tick(960);
    seq.replace_events(events.clone());
    assert_eq!(seq.get_next_events().unwrap(), &events[..2]);
    seq.advance_frames(120, 1, 48_000);
    assert_eq!(seq.get_tick(), 960);
    seq.replace_events(events.clone());
    assert_eq!(seq.get_next_events().unwrap(), &[]);
    seq.set_tick(960);
    seq.replace_events(events.clone());
    assert_eq!(seq.get_next_events().unwrap(), &events[..2]);
}

#[cfg(feature = "playback")]
#[test]
fn a_pause_edit_and_resume_does_not_strike_the_same_note_twice() {
    use ruxguitar::{AudioPlayer, PreparedScore};
    use std::sync::Arc;

    // At 120 BPM a tick spans 25 frames. The note is six frames old when
    // the first buffer ends, but the integer position still reads tick 10.
    let score = |later| {
        PreparedScore::from_tbt_events(
            vec![
                MidiEvent::new_note_on(10, 0, 60, 100, 0),
                MidiEvent::new_note_off(480, 0, 60, 0),
                MidiEvent::new_note_on(960, 0, later, 100, 0),
            ],
            1,
            120,
        )
    };
    let (tx, mut rx) = tokio::sync::watch::channel(0);
    let mut player = AudioPlayer::from_prepared(score(64), 100, None, Arc::new(tx));
    let mut render = player.attach_offline_output(48_000, 2);
    let mut buffer = [0.0; 512];
    player.play().unwrap();
    render(&mut buffer);
    player.pause();
    assert_eq!(player.get_current_tick(), 10);
    assert_eq!(*rx.borrow_and_update(), 10);

    player.replace_score(score(67)).unwrap();
    player.play().unwrap();
    render(&mut buffer);
    assert!(
        !rx.has_changed().unwrap(),
        "the only possible event was a repeated attack at tick 10"
    );

    player.seek_to_tick(10);
    render(&mut buffer);
    assert!(
        rx.has_changed().unwrap(),
        "an explicit seek must attack again"
    );
    assert_eq!(*rx.borrow_and_update(), 10);
}

#[test]
fn a_swap_on_a_rest_or_clamped_end_preserves_the_rendered_boundary() {
    let at = |tick| MidiEvent::new_note_on(tick, 0, 60, 95, 0);
    let mut seq = MidiSequencer::new(vec![at(480)]);

    // Even a rest at tick 0 can have been rendered.
    assert!(seq.get_next_events().unwrap().is_empty());
    seq.replace_events(vec![at(0), at(480)]);
    assert!(seq.get_next_events().unwrap().is_empty());
    seq.reset_ticks();
    seq.replace_events(vec![at(0), at(480)]);
    assert_eq!(seq.get_next_events().unwrap(), &[at(0)]);

    seq.set_tick(1_000);
    seq.replace_events(vec![at(480)]);
    assert_eq!(seq.get_tick(), 480);
    seq.replace_events(vec![at(480), at(960)]);
    assert!(seq.get_next_events().unwrap().is_empty());
    seq.advance_frames(120, 12_000, 48_000);
    seq.replace_events(vec![at(480), at(960)]);
    assert_eq!(seq.get_next_events().unwrap(), &[at(960)]);

    seq.set_tick(u32::MAX);
    seq.replace_events(vec![at(u32::MAX)]);
    assert_eq!(seq.get_next_events().unwrap(), &[at(u32::MAX)]);
    seq.replace_events(vec![at(u32::MAX)]);
    assert!(seq.get_next_events().is_none());
}

#[cfg(feature = "playback")]
#[test]
fn replace_and_reopen_keep_the_edited_tempo_at_a_rendered_change() {
    use ruxguitar::{AudioPlayer, PreparedScore};
    use std::sync::Arc;

    let score = |tempo| {
        PreparedScore::from_tbt_events(
            vec![
                MidiEvent::new_tempo_change(960, tempo),
                MidiEvent::new_note_on(1_000, 0, 60, 95, 0),
            ],
            1,
            120,
        )
    };
    let (tx, _rx) = tokio::sync::watch::channel(0);
    let mut player = AudioPlayer::from_prepared(score(180), 100, None, Arc::new(tx));
    let mut render = player.attach_offline_output(48_000, 2);
    player.seek_to_tick(960);
    player.play().unwrap();
    render(&mut [0.0; 2]);
    player.pause();
    assert_eq!((player.get_current_tick(), player.tempo()), (960, 180));
    player.replace_score(score(200)).unwrap();
    assert_eq!(player.tempo(), 200);
    let mut fresh = player.attach_offline_output(48_000, 2);
    player.play().unwrap();
    assert_eq!(player.tempo(), 200);
    player.seek_to_tick(960);
    assert_eq!(player.tempo(), 120);
    fresh(&mut [0.0; 2]);
    assert_eq!(player.tempo(), 200);
}
