//! Public API integration from persisted TOML through the actual encoder targets.
use clipper_storage::AppConfig;

#[test]
fn persisted_settings_project_quality_mixed_audio_and_hybrid_capacity() {
    let config: AppConfig = toml::from_str(
        r#"
[video]
width = 1600
height = 900
fps = 120
bitrate_mbps = 16
[recording]
quality = "quality"
[audio]
separate_tracks = false
[replay]
duration_seconds = 120
memory_limit_megabytes = 64
"#,
    )
    .expect("deserialize settings");

    let projection = config.storage_projection().expect("validated projection");
    assert_eq!(projection.video_bps, 24_000_000);
    assert_eq!(projection.audio_tracks, 1);
    assert_eq!(projection.audio_bps, 192_000);
    assert!(projection.variable_bitrate);
    assert_eq!(
        projection.sizes,
        [90_720_000, 181_440_000, 362_880_000, 907_200_000]
    );
    assert_eq!(projection.replay_duration_seconds, 120);
    // The buffer holds all five audio tracks (960 kbps), a clip only the written one.
    assert_eq!(projection.replay_audio_tracks, 5);
    assert_eq!(projection.replay.total_bytes, 374_400_000);
    assert_eq!(projection.replay.ram_budget_bytes, 67_108_864);
    assert_eq!(projection.replay.estimated_ssd_bytes, 307_291_136);

    // AMD's Quality encoder gets 1.25x the profile bitrate; others are unchanged.
    let amd = config
        .storage_projection_for_vendor(Some("VEN_1002"))
        .expect("validated projection");
    assert_eq!(amd.video_bps, 30_000_000);
    assert_eq!(amd.sizes[1], (30_000_000 + 192_000) * 60 / 8);
    let nvidia = config
        .storage_projection_for_vendor(Some("VEN_10DE"))
        .expect("validated projection");
    assert_eq!(nvidia, projection);
}
