use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use remote_au::crypto::ReplayWindow;
use remote_au::mixer::{JitterBuffer, Mixer};
use remote_au::protocol::{AudioFormat, MAX_PCM_CHUNK};
use remote_au::transport::{ReceiverAdapt, ReceiverEngine, SenderEngine};

fn sine_packet(seq: u64) -> Vec<u8> {
    let mut pcm = vec![0u8; MAX_PCM_CHUNK];
    let base_frame = (seq.saturating_sub(1)) * 240;
    for f in 0..240 {
        let t = (base_frame + f as u64) as f32 / 48_000.0;
        let sample = ((std::f32::consts::TAU * 440.0 * t).sin() * 12_000.0) as i16;
        let b = sample.to_le_bytes();
        let off = f * 4;
        pcm[off..off + 2].copy_from_slice(&b);
        pcm[off + 2..off + 4].copy_from_slice(&b);
    }
    pcm
}

fn non_zero_samples(pcm: &[u8]) -> usize {
    pcm.chunks_exact(2)
        .filter(|s| s[0] != 0 || s[1] != 0)
        .count()
}

#[test]
fn mixer_pull_has_zero_lock_misses_under_heavy_concurrent_control_and_ingress() {
    let mixer = Arc::new(Mixer::new(AudioFormat::canonical()));
    mixer.set_target_packets(4);
    mixer.ensure_stream("s1", "win-loopback").unwrap();
    let pkt = sine_packet(1);
    for seq in 1..=8 {
        assert!(mixer.push_packet("s1", seq, &pkt));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let m_push = Arc::clone(&mixer);
    let s_push = Arc::clone(&stop);
    let pusher = thread::spawn(move || {
        let mut seq = 9u64;
        while !s_push.load(Ordering::Relaxed) {
            let _ = m_push.push_packet("s1", seq, &pkt);
            seq += 1;
            if seq % 32 == 0 {
                m_push.touch("s1");
                let _ = m_push.set_stream_target_ms("s1", 20 + ((seq / 32) % 3) as u32 * 5);
            }
        }
    });

    let m_ctrl = Arc::clone(&mixer);
    let s_ctrl = Arc::clone(&stop);
    let controller = thread::spawn(move || {
        let mut i = 0u64;
        while !s_ctrl.load(Ordering::Relaxed) {
            let _ = m_ctrl.stats();
            let _ = m_ctrl.stream_starvations("s1");
            m_ctrl.set_master_gain(0.9 + ((i % 2) as f32) * 0.1);
            let _ = m_ctrl.set_stream_gain("s1", 1.0);
            let _ = m_ctrl.expire_idle(Duration::from_secs(60), Instant::now());
            i += 1;
        }
    });

    let mut out = vec![0u8; 512 * 4];
    for _ in 0..5_000 {
        mixer.pull(&mut out, 512);
    }

    stop.store(true, Ordering::Relaxed);
    pusher.join().unwrap();
    controller.join().unwrap();

    assert_eq!(
        mixer.lock_misses(),
        0,
        "RT audio callback must never drop frames to lock contention"
    );
    assert_eq!(mixer.callbacks(), 5_000);
    assert!(mixer.last_callback_ms() > 0);
}

#[test]
fn jitter_target_growth_does_not_silence_active_playback() {
    let mut jb = JitterBuffer::new(4, 240);
    jb.set_target_packets(4); // 20 ms

    let mut seq = 1u64;
    for _ in 0..4 {
        assert!(jb.push(seq, &sine_packet(seq)));
        seq += 1;
    }

    let mut out = vec![0u8; 240 * 4];
    // Steady playback at 20 ms target.
    for _ in 0..10 {
        jb.pull(&mut out, 240);
        assert!(
            non_zero_samples(&out) > 200,
            "steady playback should be non-silent"
        );
        assert!(jb.push(seq, &sine_packet(seq)));
        seq += 1;
    }

    // Raise target to 35 ms (7 packets) mid-stream.
    jb.set_target_packets(7);

    // Continue normal 1-packet-in / 1-packet-out cadence: playback must NOT cut to silence,
    // and smooth drift expansion should grow the buffer depth toward 7 packets.
    for tick in 0..800 {
        jb.pull(&mut out, 240);
        assert!(
            non_zero_samples(&out) > 200,
            "target growth must not produce a hard silence dropout at tick {tick}"
        );
        assert!(jb.push(seq, &sine_packet(seq)));
        seq += 1;
    }

    assert_eq!(jb.starvations, 0);
    assert!(
        jb.drift_adjustments > 0,
        "expected gentle frame insertion to expand buffer smoothly"
    );
    assert!(
        jb.queued_frames() >= 6 * 240,
        "buffer should have expanded close to 7 packets, got {} frames",
        jb.queued_frames()
    );
}

#[test]
fn jitter_handles_longrun_clock_drift_without_starvation_or_hard_skips() {
    // Simulate 30 minutes of 48 kHz audio with CoreAudio-like 512-frame callbacks
    // under both +200 ppm (sender faster) and -200 ppm (sender slower) clock drift.
    for ppm in [200.0_f64, -200.0_f64] {
        let mut jb = JitterBuffer::new(4, 240);
        jb.set_target_packets(4); // 20 ms
        let pkt = sine_packet(1);

        let mut seq = 1u64;
        for _ in 0..5 {
            assert!(jb.push(seq, &pkt));
            seq += 1;
        }

        let pull_frames = 512usize;
        let mut out = vec![0u8; pull_frames * 4];
        let sender_frames_per_pull = (pull_frames as f64) * (1.0 + ppm / 1_000_000.0);
        let mut produced_frames = 0.0_f64;
        let total_pulls = 168_750; // ~30 minutes at 512 frames / 48 kHz (10.67 ms per pull)

        let mut max_queued = 0usize;
        let mut min_queued = usize::MAX;

        for _ in 0..total_pulls {
            produced_frames += sender_frames_per_pull;
            while produced_frames >= 240.0 {
                produced_frames -= 240.0;
                assert!(jb.push(seq, &pkt));
                seq += 1;
            }
            jb.pull(&mut out, pull_frames);
            let q = jb.queued_frames();
            max_queued = max_queued.max(q);
            min_queued = min_queued.min(q);
        }

        assert_eq!(
            jb.starvations, 0,
            "ppm={ppm}: long-run drift must not starve"
        );
        assert_eq!(
            jb.discarded, 0,
            "ppm={ppm}: gentle drift compensation must avoid hard packet skips"
        );
        assert!(
            jb.drift_adjustments > 0,
            "ppm={ppm}: expected drift adjustments to engage"
        );
        assert!(
            max_queued <= 10 * 240,
            "ppm={ppm}: queued frames drifted too high ({max_queued})"
        );
        assert!(
            min_queued >= 240,
            "ppm={ppm}: queued frames drifted too low ({min_queued})"
        );
    }
}

#[test]
fn receiver_adapt_does_not_oscillate_under_steady_jitter() {
    let mut adapt = ReceiverAdapt::new();
    let mut history = Vec::new();
    for _ in 0..60 {
        history.push(adapt.observe(10_000, 0));
    }
    // Jitter floor for 10 ms jitter is the 50 ms minimum plus 10 ms, rounded up to 5 ms = 60 ms.
    assert_eq!(*history.last().unwrap(), 60);
    // Once it reaches 60 ms it must stay monotonically flat (no oscillation).
    let first_60 = history.iter().position(|&v| v == 60).unwrap();
    assert!(
        history[first_60..].iter().all(|&v| v == 60),
        "target oscillated under steady jitter: {:?}",
        &history[first_60..]
    );

    // When jitter disappears, the healthy hold accumulated while pinned at the jitter floor
    // carries over, so the step down happens on the tick where that hold reaches 5 s.
    let mut down = Vec::new();
    for _ in 0..40 {
        down.push(adapt.observe(0, 0));
    }
    let first_55 = down
        .iter()
        .position(|&v| v == 55)
        .expect("steps down to 55");
    assert!(first_55 > 0, "must not step down on the first healthy tick");
    assert!(
        down.windows(2).all(|w| w[1] <= w[0] && w[0] - w[1] <= 5),
        "recovery must shrink monotonically in 5 ms steps: {down:?}"
    );
    assert_eq!(*down.last().unwrap(), 50, "recovers to the 50 ms minimum");
}

#[test]
fn sender_ignores_zero_echo_ts_so_uptime_never_causes_fake_rtt_spike() {
    let token = [11u8; 32];
    let epoch = [22u8; 16];
    let addr = "127.0.0.1:41234".parse().unwrap();
    let mixer = Mixer::new(AudioFormat::canonical());
    let mut receiver = ReceiverEngine::new(token, epoch);
    let mut sender = SenderEngine::new(token, "long-uptime-sender".into());
    sender.bind_peer(epoch, addr, "mac-rx".into(), [3u8; 16]);

    // Only HELLO has arrived so far -> receiver's `latest_send_ts` is 0.
    receiver.handle_datagram(&sender.hello().unwrap(), addr, &mixer);
    let fb = receiver.feedback_due(Instant::now(), &mixer);
    assert_eq!(fb.len(), 1);

    // Sender has been running for 1 hour (3_600_000_000 us).
    assert!(sender.handle_feedback(&fb[0].1, 3_600_000_000));
    let snap = sender.snapshot();
    assert_eq!(
        snap.rtt_us, 0,
        "echo_send_ts_us == 0 must not produce a huge bogus RTT"
    );
    assert_eq!(
        snap.target_buffer_ms, 50,
        "bogus RTT must not inflate target_buffer_ms"
    );
}

#[test]
fn expired_session_reactivation_resets_starvation_baseline_and_keeps_replay_security() {
    let token = [33u8; 32];
    let epoch = [44u8; 16];
    let addr = "127.0.0.1:41235".parse().unwrap();
    let mixer = Mixer::new(AudioFormat::canonical());
    mixer.set_target_packets(1);
    let mut receiver = ReceiverEngine::new(token, epoch);
    let mut sender = SenderEngine::new(token, "win-tx".into());
    sender.bind_peer(epoch, addr, "mac-rx".into(), [5u8; 16]);

    let old_hello = sender.hello().unwrap();
    receiver.handle_datagram(&old_hello, addr, &mixer);
    let pkt = sine_packet(1);
    receiver.handle_datagram(&sender.audio(&pkt, 10_000).unwrap(), addr, &mixer);

    // Drain + starve 3 times so `starvations_mark` advances to 3.
    let mut out = vec![0u8; MAX_PCM_CHUNK];
    mixer.pull(&mut out, 240);
    for s in 0..3 {
        mixer.pull(&mut out, 240); // starves
        receiver.handle_datagram(
            &sender.audio(&pkt, 20_000 + s * 10_000).unwrap(),
            addr,
            &mixer,
        );
        mixer.pull(&mut out, 240);
    }
    let t0 = Instant::now();
    let _ = receiver.feedback_due(t0, &mixer);

    // Idle-expire the peer.
    receiver.expire(
        Duration::from_secs(10),
        t0 + Duration::from_secs(11),
        &mixer,
    );
    assert_eq!(receiver.peer_count(), 0);

    // Replayed old HELLO must still be rejected.
    receiver.handle_datagram(&old_hello, addr, &mixer);
    assert_eq!(receiver.peer_count(), 0);

    // Fresh HELLO with higher counter reactivates cleanly with a fresh starvation baseline.
    receiver.handle_datagram(&sender.hello().unwrap(), addr, &mixer);
    assert_eq!(receiver.peer_count(), 1);
    receiver.handle_datagram(&sender.audio(&pkt, 90_000).unwrap(), addr, &mixer);
    mixer.pull(&mut out, 240);
    mixer.pull(&mut out, 240); // 1 new starvation on the new JitterBuffer

    let _ = receiver.feedback_due(t0 + Duration::from_secs(12), &mixer);
    let report = receiver.reports().into_iter().next().unwrap();
    assert!(
        report.buffer_ms >= 35,
        "reactivated session must respond to first starvation immediately, got {} ms",
        report.buffer_ms
    );
}

#[test]
fn late_packets_behind_loss_horizon_stay_safe_and_bounded() {
    let token = [55u8; 32];
    let epoch = [66u8; 16];
    let addr = "127.0.0.1:41236".parse().unwrap();
    let mixer = Mixer::new(AudioFormat::canonical());
    let mut receiver = ReceiverEngine::new(token, epoch);
    let mut sender = SenderEngine::new(token, "late-tx".into());
    sender.bind_peer(epoch, addr, "mac-rx".into(), [6u8; 16]);
    receiver.handle_datagram(&sender.hello().unwrap(), addr, &mixer);

    let pkt = sine_packet(1);
    let mut packets = Vec::new();
    for i in 1..=200u64 {
        packets.push(sender.audio(&pkt, i * 5_000).unwrap());
    }
    // Deliver packets 10..=200 first so loss_cursor advances well past 1..=9.
    for p in &packets[9..] {
        receiver.handle_datagram(p, addr, &mixer);
    }
    // Now deliver the 9 very-late packets (behind loss_cursor, still inside ReplayWindow).
    for p in &packets[..9] {
        receiver.handle_datagram(p, addr, &mixer);
    }
    let report = receiver.reports().into_iter().next().unwrap();
    assert_eq!(report.received, 200);
}

#[test]
fn replay_window_in_place_slide_matches_exact_semantics_over_long_run() {
    for width in [64usize, 100, 2048] {
        let mut w = ReplayWindow::new(width);
        // Sequential beyond 10x window width.
        for seq in 1..=5_000u64 {
            assert!(w.commit(seq), "width={width} fresh seq={seq}");
            assert!(!w.commit(seq), "width={width} dup seq={seq}");
        }
        // Boundary checks around base = 5000 - width + 1.
        let base = 5_000 - (width as u64) + 1;
        assert!(!w.commit(base));
        assert!(!w.commit(base - 1));
        // Jump ahead by half a window, leaving a gap, then fill out-of-order inside window.
        let jump = 5_000 + (width as u64 / 2);
        assert!(w.commit(jump));
        for seq in (5_001..jump).rev() {
            assert!(w.commit(seq), "width={width} ooo seq={seq}");
            assert!(!w.commit(seq), "width={width} ooo dup seq={seq}");
        }
        // Jump beyond full window resets cleanly and rejects old sequences.
        let far = jump + (width as u64) + 13;
        assert!(w.commit(far));
        assert!(!w.commit(far));
        assert!(!w.commit(jump));
        assert!(w.commit(far - (width as u64) + 1));
        assert!(!w.commit(far - (width as u64)));
    }
}
