//! Run with cargo test --release --lib benchmark_hls_vod -- --ignored --nocapture
use super::*;
use crate::packet::{TimeDelta, TimePoint};

fn packets(minutes: u64, rate: u64) -> Vec<PacketRef> {
    (0..minutes * 60 * rate)
        .map(|i| {
            let ms = i * 1000 / rate;
            PacketRef {
                pts: TimePoint::millis(ms),
                dts: TimePoint::millis(ms),
                duration: TimeDelta::millis((i + 1) * 1000 / rate - ms),
                keyframe: i % (rate * 6) == 0,
                size: 5,
                source_offset: 0,
            }
        })
        .collect()
}

#[test]
#[ignore = "release-mode throughput benchmark"]
fn benchmark_hls_vod() {
    let bytes = &[0u8, 0, 0, 1, 0x65][..];
    for minutes in [10, 60] {
        let mut tracks = tests::test_plan_with_one_window().tracks;
        tracks.video.packets = packets(minutes, 24);
        tracks.audio.packets = packets(minutes, 47);
        for ts in [true, false] {
            let mut elapsed = Vec::new();
            let mut total = 0;
            for _ in 0..3 {
                let start = std::time::Instant::now();
                let windows = segment_windows(&tracks.video.packets, 6000);
                std::hint::black_box(index_windows_and_estimate_bandwidth(&mut tracks, &windows));
                total = 0;
                for window in windows {
                    let segment = if ts {
                        mux_segment(bytes, &tracks, window)
                    } else {
                        mux_fmp4_segment(bytes, &tracks, window)
                    }
                    .unwrap();
                    total += std::hint::black_box(segment).len();
                }
                elapsed.push(start.elapsed());
            }
            elapsed.sort();
            eprintln!(
                "{minutes}m TS={ts} bytes={total} median={:?} runs={elapsed:?}",
                elapsed[1]
            );
        }
    }
}

#[test]
fn indexed_mux_matches_full_scan_across_reordered_boundaries() {
    let bytes = &[0u8, 0, 0, 1, 0x65][..];
    let mut tracks = tests::test_plan_with_one_window().tracks;
    tracks.video.packets = packets(1, 24);
    tracks.audio.packets = packets(1, 47);
    let windows = segment_windows(&tracks.video.packets, 6000);
    tracks.video.packets.swap(143, 144);
    let original = tracks.clone();
    index_windows_and_estimate_bandwidth(&mut tracks, &windows);
    for window in windows {
        assert!(tracks.video.candidates(window).len() <= 145);
        assert_eq!(tracks.audio.candidates(window).len(), 282);
        assert_eq!(
            mux_segment(bytes, &tracks, window).unwrap(),
            mux_segment(bytes, &original, window).unwrap()
        );
        assert_eq!(
            mux_fmp4_segment(bytes, &tracks, window).unwrap(),
            mux_fmp4_segment(bytes, &original, window).unwrap()
        );
    }
}

#[test]
fn complete_interleaved_fragment_must_fit_output_budget() {
    let data = [0u8, 0, 0, 1, 0x65];
    let mut tracks = tests::test_plan_with_one_window().tracks;
    tracks.video.packets = packets(1, 24);
    tracks.audio.packets = packets(1, 47);
    let window = segment_windows(&tracks.video.packets, 6000)[0];
    let expected = mux_fmp4_segment(&data, &tracks, window).unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), data).unwrap();
    let render = |output_bytes| {
        let policy = crate::ResourcePolicy {
            output_bytes,
            ..Default::default()
        };
        let source = MappedMediaFile::open_with_context(
            file.path(),
            crate::EngineRuntime::new(policy).unwrap(),
            Default::default(),
        )
        .unwrap();
        mux_fmp4_segment(&source, &tracks, window)
    };
    assert_eq!(render(expected.len()).unwrap(), expected);
    let HlsError::Internal(err) = render(expected.len() - 1).unwrap_err() else {
        panic!("expected output limit error")
    };
    assert!(
        matches!(err.downcast_ref::<crate::ResourceError>(), Some(crate::ResourceError::Exceeded {resource:"HLS output",requested,..}) if *requested == expected.len() as u64)
    );
}
