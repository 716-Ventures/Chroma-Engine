# HLS window indexing benchmark

The retained VOD planner records each window's first and last candidate packet
during bandwidth estimation. Both muxers and their budget checks use these
ranges. Each range still passes through the presentation timestamp filter
because decode order can interleave packets from neighboring windows.
Widely reordered timestamps can increase the candidate count.

## Release measurements

The baseline used commit `6f64d9e` with the same benchmark harness calling
the original bandwidth estimator. Each time is the median of three runs on
macOS arm64 with Rust 1.99.0. Total output sizes matched in every pair.

| Duration | Format | Full scan | Indexed | Speedup | Output bytes |
| --- | --- | ---: | ---: | ---: | ---: |
| 10 min | MPEG-TS | 25.032 ms | 6.103 ms | 4.1× | 8,046,400 |
| 10 min | fMP4 | 18.389 ms | 1.996 ms | 9.2× | 1,002,600 |
| 60 min | MPEG-TS | 637.422 ms | 36.870 ms | 17.3× | 48,278,400 |
| 60 min | fMP4 | 620.582 ms | 11.996 ms | 51.7× | 6,015,600 |

## Reproduction

Run the [benchmark](../../src/hls/benchmark.rs) from the repository root.

```sh
cargo test --locked --release --lib benchmark_hls_vod -- --ignored --nocapture
```

Each synthetic second contains 24 video and 47 audio packets with five-byte
payloads. Six-second windows yield 100 or 600 segments. Timing starts after
packet generation and includes window planning, bandwidth calculation, index
construction, budget checks, and in-memory muxing of every segment.

The tiny payloads emphasize packet traversal. File reads, container parsing,
playlist publication, codecs, and network delivery are outside the measurement.
Production speedups will depend on payload sizes, storage, and timestamp order.
A separate regression test compares both muxers byte for byte against full
scans with packets reordered across a segment boundary.
