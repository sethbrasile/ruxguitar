use ruxguitar::{MidiEvent, PreparedScore};

#[test]
fn replay_keeps_program_pitch_and_controller_state_without_note_commands() {
    let msg = |cmd, data| MidiEvent::new_midi_message(1, 0, 0, cmd, data, 100);
    let events = vec![
        msg(0xC0, 19),
        msg(0xB0, 7),
        msg(0x90, 60),  // attack
        msg(0xB0, 64),  // hold pedal
        msg(0x80, 60),  // release
        msg(0xB0, 120), // all sound off
        msg(0xB0, 121), // reset controllers
        msg(0xB0, 123), // all notes off
        msg(0xE0, 0),
    ];
    let score = PreparedScore::from_tbt_events(events.clone(), 1, 120);
    assert_eq!(score.events(), events);
    assert!(score.state_before(1).is_empty());
    assert_eq!(
        score.state_before(2),
        &[msg(0xC0, 19), msg(0xB0, 7), msg(0xB0, 121), msg(0xE0, 0)]
    );
}

#[test]
#[cfg(feature = "playback")]
fn seeking_past_a_raw_attack_does_not_play_it() {
    use ruxguitar::AudioPlayer;
    use std::sync::Arc;

    let score = PreparedScore::from_tbt_events(
        vec![
            MidiEvent::new_midi_message(1, 0, 0, 0xC0, 19, 0),
            MidiEvent::new_midi_message(10, 0, 0, 0x90, 60, 100),
            MidiEvent::new_midi_message(960, 0, 0, 0x80, 60, 0),
        ],
        1,
        120,
    );
    let (tx, _rx) = tokio::sync::watch::channel(0);
    let mut player = AudioPlayer::from_prepared(score, 100, None, Arc::new(tx));
    let mut output = player.attach_offline_output(48_000, 2);
    let mut buf = [f32::NAN; 4096];
    player.seek_to_tick(11);
    player.play().unwrap();
    output(&mut buf);
    assert!(buf.iter().all(|&x| x == 0.0));
    player.seek_to_tick(10);
    output(&mut buf);
    assert!(buf.iter().any(|&x| x != 0.0));
}

#[test]
fn controllers_and_tempo_do_not_send_note_notifications() {
    assert!(MidiEvent::new_note_on(0, 0, 60, 90, 0).is_note_event());
    assert!(MidiEvent::new_note_off(0, 0, 60, 0).is_note_event());
    assert!(MidiEvent::new_midi_message(0, 0, 0, 0x90, 60, 90).is_note_event());
    assert!(!MidiEvent::new_midi_message(0, 0, 0, 0xB0, 7, 90).is_note_event());
    assert!(!MidiEvent::new_tempo_change(0, 160).is_note_event());
}
