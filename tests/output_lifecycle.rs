#![cfg(feature = "playback")]

use ruxguitar::{AudioPlayer, MidiEvent, PreparedScore};
use std::sync::Arc;

fn player() -> AudioPlayer {
    let score = PreparedScore::from_tbt_events(
        vec![
            MidiEvent::new_note_on(0, 0, 60, 100, 0),
            MidiEvent::new_note_off(960, 0, 60, 0),
        ],
        1,
        120,
    );
    let (tx, _rx) = tokio::sync::watch::channel(0);
    AudioPlayer::from_prepared(score, 100, None, Arc::new(tx))
}

#[test]
fn a_failed_device_cannot_render_or_move_the_cursor_again() {
    let mut p = player();
    let mut old = p.attach_offline_output(48_000, 2);
    p.play().unwrap();
    let mut buf = [0.0; 4096];
    old(&mut buf);
    let failed_at = p.get_current_tick();
    assert!(failed_at > 0 && buf.iter().any(|&s| s != 0.0));
    p.mark_output_failed();
    assert!(p.output_failed() && !p.is_playing());
    buf.fill(f32::NAN);
    old(&mut buf);
    assert_eq!(p.get_current_tick(), failed_at);
    assert!(buf.iter().all(|&s| s == 0.0));

    p.pause();
    assert!(p.output_failed());
    assert!(p.play().is_err());
    let mut fresh = p.attach_offline_output(48_000, 2);
    p.seek_to_tick(0);
    p.play().unwrap();
    old(&mut buf);
    assert_eq!(p.get_current_tick(), 0);
    assert!(buf.iter().all(|&s| s == 0.0));
    fresh(&mut buf);
    assert!(buf.iter().any(|&s| s != 0.0));
    assert!(p.get_current_tick() > 0);
}

#[test]
fn retrying_without_pause_retires_the_previous_callback() {
    let mut p = player();
    let mut old = p.attach_offline_output(48_000, 2);
    p.play().unwrap();
    p.mark_output_failed();
    assert!(p.prepare_output().is_err());
    let mut new = p.attach_offline_output(48_000, 2);
    p.play().unwrap();
    let mut buf = [f32::NAN; 4096];
    old(&mut buf);
    assert_eq!(p.get_current_tick(), 0);
    assert!(buf.iter().all(|&s| s == 0.0));
    new(&mut buf);
    assert!(p.get_current_tick() > 0);
    assert!(buf.iter().any(|&s| s != 0.0));
}

#[test]
fn toggle_pauses_resumes_and_stays_stopped_when_an_output_is_missing() {
    let mut p = player();
    let mut render = p.attach_offline_output(48_000, 2);
    let mut buf = [0.0; 4096];
    p.toggle_play();
    render(&mut buf);
    let tick = p.get_current_tick();
    assert!(tick > 0 && p.is_playing());
    p.toggle_play();
    render(&mut buf);
    assert!(!p.is_playing());
    assert_eq!(p.get_current_tick(), tick);
    assert!(buf.iter().all(|&s| s == 0.0));
    p.toggle_play();
    render(&mut buf);
    assert!(p.is_playing() && p.get_current_tick() > tick);
    p.mark_output_failed();
    p.toggle_play();
    assert!(!p.is_playing());
}

#[test]
fn callback_on_another_thread_observes_seek_swap_stop_and_play() {
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;

    let mut p = player();
    let mut render = p.attach_offline_output(48_000, 2);
    let (request, pending) = sync_channel::<()>(0);
    let (reply, done) = sync_channel(0);
    let worker = std::thread::spawn(move || {
        while pending.recv().is_ok() {
            let mut samples = [f32::NAN; 4096];
            render(&mut samples);
            assert!(samples.iter().all(|s| s.is_finite()));
            reply.send(samples.iter().any(|&s| s != 0.0)).unwrap();
        }
    });
    let buffer = || {
        request.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    p.play().unwrap();
    assert!(buffer());
    p.seek_to_tick(480);
    p.replace_score(PreparedScore::from_tbt_events(
        vec![
            MidiEvent::new_note_on(480, 1, 67, 95, 0),
            MidiEvent::new_note_off(960, 1, 67, 0),
        ],
        2,
        120,
    ))
    .unwrap();
    assert!(buffer());
    assert!(p.get_current_tick() > 480);
    p.stop();
    assert!(!buffer());
    assert_eq!(p.get_current_tick(), 0);
    p.seek_to_tick(480);
    p.play().unwrap();
    assert!(buffer());
    p.mark_output_failed();
    let stopped = p.get_current_tick();
    assert!(!buffer());
    assert_eq!(p.get_current_tick(), stopped);
    drop(request);
    worker.join().unwrap();
}
