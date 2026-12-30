use std::io::Cursor;
use std::net::{Shutdown, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wisp_ipc::{
    ClipAudioTrackMeta, ClipBookmarkMeta, ClipClockMeta, ClipSidecar, CompanionAction,
    CompanionClient, CompanionEnvelopeReq, CompanionEvent, CompanionRequest, CompanionResponse,
    DaemonEndpointFile, ExtensionManifest, InstallFlavor, IpcError, PROTOCOL_VERSION,
    SIDECARS_SUBDIR_NAME, WISP_METADATA_DIR_NAME, clip_sidecar_path, constant_time_eq,
    detect_vfr_drop_flag, discover_extensions, encode_json_frame, find_clip_sidecar_path,
    legacy_clip_sidecar_path, read_json_frame, read_sidecar, write_json_frame,
    write_sidecar_atomic,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("wisp_ipc_{label}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn daemon_endpoint_backward_compatible_with_legacy_toml() {
    let legacy = r#"
port = 51234
token = "0123456789abcdef0123456789abcdef"
pid = 4242
install_dir = "C:\\Users\\Alice\\AppData\\Local\\Wisp"
"#;
    let parsed = DaemonEndpointFile::parse_toml(legacy).expect("legacy daemon.ipc parses");
    assert_eq!(parsed.port, 51234);
    assert_eq!(parsed.pid, 4242);
    assert_eq!(parsed.protocol_version, PROTOCOL_VERSION);
    assert_eq!(parsed.companion_port, None);
    assert_eq!(parsed.install_flavor, InstallFlavor::Oss);

    let modern = DaemonEndpointFile {
        port: 51234,
        token: "0123456789abcdef0123456789abcdef".into(),
        pid: 4242,
        install_dir: Some("C:\\Wisp".into()),
        protocol_version: PROTOCOL_VERSION,
        companion_port: Some(51235),
        app_version: Some("0.1.0".into()),
        install_flavor: InstallFlavor::Official,
    };
    let text = modern
        .to_toml_pretty()
        .expect("serialize modern daemon.ipc");
    let roundtrip = DaemonEndpointFile::parse_toml(&text).expect("roundtrip modern daemon.ipc");
    assert_eq!(roundtrip, modern);
}

#[test]
fn clip_sidecar_flattens_qpc_clock_metadata_and_roundtrips_atomically() {
    let dir = unique_temp_dir("sidecar");
    let clip_path = dir.join("Wisp_2026-12-27_09-30-00.mp4");
    let sidecar_path = clip_sidecar_path(&clip_path);
    assert_eq!(
        sidecar_path,
        dir.join(WISP_METADATA_DIR_NAME)
            .join(SIDECARS_SUBDIR_NAME)
            .join("Wisp_2026-12-27_09-30-00.wisp.json")
    );
    assert_eq!(
        sidecar_path.file_name().and_then(|s| s.to_str()),
        Some("Wisp_2026-12-27_09-30-00.wisp.json")
    );

    let sidecar = ClipSidecar {
        schema_version: 1,
        clip_id: "Wisp_2026-12-27_09-30-00".into(),
        filename: "Wisp_2026-12-27_09-30-00.mp4".into(),
        game_exe: Some("VALORANT-Win64-Shipping.exe".into()),
        game: Some("Valorant".into()),
        game_mode: Some("Competitive".into()),
        map_name: Some("Ascent".into()),
        recorded_utc_ms: Some(1_765_714_500_000),
        duration_ms: 30_000,
        size_bytes: Some(18_500_000),
        audio_tracks: vec![ClipAudioTrackMeta {
            index: 0,
            name: "Game Audio".into(),
            sample_rate_hz: Some(48_000),
            channels: Some(2),
        }],
        tags: vec!["3K".into()],
        bookmarks: vec![ClipBookmarkMeta {
            offset_ms: 14_250,
            label: "Kill".into(),
            source: Some("auto-clip".into()),
        }],
        match_id: Some("match-uuid-1234".into()),
        round: Some(7),
        local_agent: Some("Jett".into()),
        clock: ClipClockMeta {
            clip_start_qpc: Some(123_456_789_000),
            qpc_freq: Some(10_000_000),
            clip_start_unix_ms: Some(1_765_714_470_000),
            fps_nom: Some(60),
            vfr_drop_flag: Some(false),
            resolution: Some([1920, 1080]),
        },
    };

    write_sidecar_atomic(&sidecar_path, &sidecar).expect("write sidecar");
    let raw_json = std::fs::read_to_string(&sidecar_path).expect("read raw json");
    let val: serde_json::Value = serde_json::from_str(&raw_json).expect("valid json");
    // Verify exact top-level QPC clock keys per Sync Contract #2.
    assert_eq!(val["clip_start_qpc"], 123_456_789_000_i64);
    assert_eq!(val["qpc_freq"], 10_000_000_i64);
    assert_eq!(val["clip_start_unix_ms"], 1_765_714_470_000_i64);
    assert_eq!(val["fps_nom"], 60);
    assert_eq!(val["vfr_drop_flag"], false);
    assert_eq!(val["resolution"], serde_json::json!([1920, 1080]));

    let loaded = read_sidecar(&sidecar_path).expect("read sidecar");
    assert_eq!(loaded, sidecar);
    assert_eq!(
        find_clip_sidecar_path(&clip_path),
        Some(sidecar_path.clone())
    );

    // Legacy root `<stem>.wisp.json` sidecars remain discoverable via `find_clip_sidecar_path`.
    let legacy_clip = dir.join("LegacyClip.mp4");
    let legacy_sidecar = legacy_clip_sidecar_path(&legacy_clip);
    assert_eq!(legacy_sidecar, dir.join("LegacyClip.wisp.json"));
    write_sidecar_atomic(&legacy_sidecar, &sidecar).expect("write legacy sidecar");
    assert_eq!(find_clip_sidecar_path(&legacy_clip), Some(legacy_sidecar));

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        let attrs = std::fs::metadata(dir.join(WISP_METADATA_DIR_NAME))
            .expect("wisp meta dir metadata")
            .file_attributes();
        assert_ne!(
            attrs & FILE_ATTRIBUTE_HIDDEN,
            0,
            ".wisp metadata directory must carry FILE_ATTRIBUTE_HIDDEN on Windows"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vfr_drop_flag_detects_missing_frames_without_false_positives() {
    // 60 fps = 166,666 HNS per frame
    let steady: Vec<i64> = (0..10).map(|i| i * 166_667).collect();
    assert!(!detect_vfr_drop_flag(&steady, 60));

    let mut dropped = steady;
    dropped[5] += 200_000; // >1.75x frame gap
    assert!(detect_vfr_drop_flag(&dropped, 60));
}

#[test]
fn extension_manifest_discovery_filters_invalid_and_traversal_paths() {
    let dir = unique_temp_dir("ext");
    let abs_exe = dir.join("companion.exe");

    let valid = ExtensionManifest {
        schema_version: 1,
        id: "match-review".into(),
        display_name: "Match Review Companion".into(),
        version: "0.1.0".into(),
        executable_path: abs_exe.clone(),
        default_args: vec!["--ipc".into()],
        capabilities: vec!["match-review".into(), "aim-trace".into()],
        min_protocol: 1,
        max_protocol: Some(2),
    };
    std::fs::write(
        dir.join("match-review.json"),
        serde_json::to_string_pretty(&valid).unwrap(),
    )
    .unwrap();

    // Bad traversal manifest must be rejected silently.
    let bad = ExtensionManifest {
        id: "evil".into(),
        display_name: "Evil".into(),
        executable_path: dir.join("..").join("evil.exe"),
        ..valid.clone()
    };
    std::fs::write(
        dir.join("evil.json"),
        serde_json::to_string_pretty(&bad).unwrap(),
    )
    .unwrap();

    // Bad slug manifest must be rejected silently.
    let bad_slug = ExtensionManifest {
        id: "../Escape".into(),
        ..valid
    };
    std::fs::write(
        dir.join("bad-slug.json"),
        serde_json::to_string_pretty(&bad_slug).unwrap(),
    )
    .unwrap();

    let found = discover_extensions(&dir, PROTOCOL_VERSION);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].manifest.id, "match-review");
    assert!(found[0].protocol_compatible);
    assert!(found[0].manifest.has_capability("match-review"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn companion_action_and_protocol_preserve_unknown_fields_and_custom_actions() {
    let custom = CompanionAction::parse("future-v2-action");
    assert_eq!(custom, CompanionAction::Custom("future-v2-action".into()));
    let json = serde_json::to_string(&custom).unwrap();
    assert_eq!(json, "\"future-v2-action\"");
    let back: CompanionAction = serde_json::from_str(&json).unwrap();
    assert_eq!(back, custom);

    // Unknown additive JSON fields must be ignored gracefully (forward-compat guarantee).
    let future_sidecar = r#"{
        "schema_version": 2,
        "clip_id": "abc",
        "filename": "abc.mp4",
        "duration_ms": 15000,
        "clip_start_qpc": 999,
        "future_field_from_v2": {"nested": true}
    }"#;
    let parsed: ClipSidecar = serde_json::from_str(future_sidecar).expect("ignore unknown fields");
    assert_eq!(parsed.clip_id, "abc");
    assert_eq!(parsed.clock.clip_start_qpc, Some(999));
}

#[test]
fn companion_client_roundtrip_rpc_and_event_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "fedcba9876543210fedcba9876543210".to_string();
    let server_token = token.clone();

    let handle = thread::spawn(move || {
        // Handle 1: Hello
        let (mut s1, _) = listener.accept().unwrap();
        let req1: CompanionEnvelopeReq = read_json_frame(&mut s1).unwrap();
        assert!(constant_time_eq(
            req1.token.as_bytes(),
            server_token.as_bytes()
        ));
        assert!(matches!(req1.request, CompanionRequest::Hello { .. }));
        write_json_frame(
            &mut s1,
            &CompanionResponse::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                app_version: "0.1.0".into(),
                install_flavor: InstallFlavor::Oss,
                pid: 777,
                capabilities: vec!["clips".into(), "events".into()],
            },
        )
        .unwrap();

        // Handle 2: SubscribeEvents + push ClipSaved + ShutdownRequested
        let (mut s2, _) = listener.accept().unwrap();
        let req2: CompanionEnvelopeReq = read_json_frame(&mut s2).unwrap();
        assert!(matches!(
            req2.request,
            CompanionRequest::SubscribeEvents { .. }
        ));
        write_json_frame(
            &mut s2,
            &CompanionResponse::Subscribed {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        write_json_frame(
            &mut s2,
            &CompanionResponse::Event {
                seq: 1,
                event: CompanionEvent::ClipSaved {
                    clip_path: PathBuf::from("C:\\Clips\\test.mp4"),
                    sidecar: Box::new(ClipSidecar {
                        clip_id: "test".into(),
                        filename: "test.mp4".into(),
                        duration_ms: 12_000,
                        clock: ClipClockMeta {
                            clip_start_qpc: Some(500_000),
                            qpc_freq: Some(10_000_000),
                            clip_start_unix_ms: Some(1_700_000_000_000),
                            fps_nom: Some(60),
                            vfr_drop_flag: Some(false),
                            resolution: Some([1920, 1080]),
                        },
                        ..ClipSidecar::default()
                    }),
                },
            },
        )
        .unwrap();
        write_json_frame(
            &mut s2,
            &CompanionResponse::Event {
                seq: 2,
                event: CompanionEvent::ShutdownRequested {
                    reason: "upgrade".into(),
                },
            },
        )
        .unwrap();
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));
    let hello = client.hello("test-companion", "0.1.0").expect("hello");
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_eq!(hello.pid, 777);

    let mut stream = client.subscribe_events(vec![]).expect("subscribe");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let (seq1, ev1) = stream.next_event().expect("clip saved event");
    assert_eq!(seq1, 1);
    assert_eq!(ev1.topic_name(), "clip-saved");
    match ev1 {
        CompanionEvent::ClipSaved { sidecar, .. } => {
            assert_eq!(sidecar.clock.qpc_freq, Some(10_000_000));
            assert_eq!(sidecar.clock.resolution, Some([1920, 1080]));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let (seq2, ev2) = stream.next_event().expect("shutdown event");
    assert_eq!(seq2, 2);
    assert_eq!(ev2.topic_name(), "shutdown-requested");

    handle.join().expect("server thread finished");
}

#[test]
fn encode_json_frame_preserves_length_prefixed_wire_format() {
    let req = CompanionEnvelopeReq {
        token: "abcd".into(),
        request: CompanionRequest::Ping,
    };
    let encoded = encode_json_frame(&req).expect("encode frame");
    assert!(encoded.len() > 4);
    let declared_len = u32::from_le_bytes(encoded[..4].try_into().unwrap()) as usize;
    assert_eq!(declared_len, encoded.len() - 4);

    let mut cursor = Cursor::new(encoded);
    let decoded: CompanionEnvelopeReq = read_json_frame(&mut cursor).expect("decode frame");
    assert_eq!(decoded, req);
}

#[test]
fn companion_session_reuses_connection_and_reconnects_after_server_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "0123456789abcdef0123456789abcdef".to_string();
    let server_token = token.clone();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = Arc::clone(&accepts);

    let server = thread::spawn(move || {
        // Connection 1: serve 3 sequential RPCs on the same TCP stream, then close (EOF).
        let (mut s1, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        for _ in 0..3 {
            let env: CompanionEnvelopeReq = read_json_frame(&mut s1).unwrap();
            assert!(constant_time_eq(
                env.token.as_bytes(),
                server_token.as_bytes()
            ));
            let resp = match env.request {
                CompanionRequest::Hello { .. } => CompanionResponse::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    app_version: "0.1.0".into(),
                    install_flavor: InstallFlavor::Oss,
                    pid: 101,
                    capabilities: vec!["clips".into()],
                },
                CompanionRequest::Ping => CompanionResponse::Pong {
                    pid: 101,
                    protocol_version: PROTOCOL_VERSION,
                },
                other => panic!("unexpected request: {other:?}"),
            };
            write_json_frame(&mut s1, &resp).unwrap();
        }
        drop(s1);

        // Connection 2: accept transparent reconnect after EOF and serve 2 more pings.
        let (mut s2, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        for _ in 0..2 {
            let env: CompanionEnvelopeReq = read_json_frame(&mut s2).unwrap();
            assert!(constant_time_eq(
                env.token.as_bytes(),
                server_token.as_bytes()
            ));
            assert_eq!(env.request, CompanionRequest::Ping);
            write_json_frame(
                &mut s2,
                &CompanionResponse::Pong {
                    pid: 202,
                    protocol_version: PROTOCOL_VERSION,
                },
            )
            .unwrap();
        }
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));
    let mut session = client.connect_session().expect("connect session");

    let hello = session.hello("bench-companion", "0.1.0").expect("hello");
    assert_eq!(hello.pid, 101);
    assert_eq!(session.ping().expect("ping 1"), (101, PROTOCOL_VERSION));
    assert_eq!(session.ping().expect("ping 2"), (101, PROTOCOL_VERSION));
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "all 3 RPCs must reuse one TCP connection"
    );

    // Server closed connection 1; session must transparently reconnect and succeed.
    assert_eq!(
        session.ping().expect("ping after eof reconnect"),
        (202, PROTOCOL_VERSION)
    );
    assert_eq!(
        session.ping().expect("second ping on reconnected stream"),
        (202, PROTOCOL_VERSION)
    );
    assert_eq!(accepts.load(Ordering::SeqCst), 2);

    server.join().expect("server thread finished");
}

#[test]
fn companion_session_interoperates_with_legacy_single_request_server() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();

    let server = thread::spawn(move || {
        // Legacy daemon closes the TCP stream after every single request.
        for i in 1..=3_u32 {
            let (mut s, _) = listener.accept().unwrap();
            let env: CompanionEnvelopeReq = read_json_frame(&mut s).unwrap();
            assert_eq!(env.request, CompanionRequest::Ping);
            write_json_frame(
                &mut s,
                &CompanionResponse::Pong {
                    pid: i,
                    protocol_version: PROTOCOL_VERSION,
                },
            )
            .unwrap();
        }
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));
    let mut session = client.connect_session().expect("connect session");
    for expected_pid in 1..=3_u32 {
        assert_eq!(
            session.ping().expect("legacy fallback ping"),
            (expected_pid, PROTOCOL_VERSION)
        );
    }

    server.join().expect("server thread finished");
}

#[test]
fn companion_session_never_retries_non_idempotent_rpcs_after_write() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
    let mutating_calls = Arc::new(AtomicUsize::new(0));
    let mutating_calls_bg = Arc::clone(&mutating_calls);

    let server = thread::spawn(move || {
        // 4 mutating RPCs; for each one:
        //   1. Serve Ping on the reused stream.
        //   2. Receive the mutating RPC, record execution, and drop the socket without replying
        //      (simulating a daemon crash/reset right after executing the side effect).
        //   3. Accept the client's next fresh connection for a recovery Ping.
        for case_idx in 0..4_u32 {
            let (mut s, _) = listener.accept().unwrap();
            let ping_env: CompanionEnvelopeReq = read_json_frame(&mut s).unwrap();
            assert_eq!(ping_env.request, CompanionRequest::Ping);
            write_json_frame(
                &mut s,
                &CompanionResponse::Pong {
                    pid: 100 + case_idx,
                    protocol_version: PROTOCOL_VERSION,
                },
            )
            .unwrap();

            let mut_env: CompanionEnvelopeReq = read_json_frame(&mut s).unwrap();
            match (case_idx, mut_env.request) {
                (0, CompanionRequest::TriggerManualClip { .. })
                | (1, CompanionRequest::OpenClipAt { .. })
                | (2, CompanionRequest::LaunchCompanion { .. })
                | (3, CompanionRequest::ReportReady { .. }) => {
                    mutating_calls_bg.fetch_add(1, Ordering::SeqCst);
                }
                other => panic!("unexpected mutating RPC for case {case_idx}: {other:?}"),
            }
            // Drop socket after executing side effect without sending response.
            let _ = s.shutdown(Shutdown::Both);
            drop(s);

            // Next call must be the client's recovery Ping on a brand-new connection —
            // never a duplicate of the mutating RPC!
            let (mut s_next, _) = listener.accept().unwrap();
            let next_env: CompanionEnvelopeReq = read_json_frame(&mut s_next).unwrap();
            assert_eq!(
                next_env.request,
                CompanionRequest::Ping,
                "mutating RPC case {case_idx} must not be retried"
            );
            write_json_frame(
                &mut s_next,
                &CompanionResponse::Pong {
                    pid: 200 + case_idx,
                    protocol_version: PROTOCOL_VERSION,
                },
            )
            .unwrap();
        }
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));
    let mut session = client.connect_session().expect("connect session");

    // Case 0: TriggerManualClip
    assert_eq!(
        session.ping().expect("pre-trigger ping"),
        (100, PROTOCOL_VERSION)
    );
    assert!(matches!(
        session.trigger_manual_clip(Some(30), Some("ace".into())),
        Err(IpcError::Io(_))
    ));
    assert_eq!(mutating_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        session.ping().expect("post-trigger recovery ping"),
        (200, PROTOCOL_VERSION)
    );

    // Case 1: OpenClipAt (open fresh session so server loop aligns with accept)
    let mut session = client.connect_session().expect("connect session 1");
    assert_eq!(
        session.ping().expect("pre-open ping"),
        (101, PROTOCOL_VERSION)
    );
    assert!(matches!(
        session.open_clip_at(PathBuf::from("C:\\Clips\\a.mp4"), 1500, true),
        Err(IpcError::Io(_))
    ));
    assert_eq!(mutating_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        session.ping().expect("post-open recovery ping"),
        (201, PROTOCOL_VERSION)
    );

    // Case 2: LaunchCompanion
    let mut session = client.connect_session().expect("connect session 2");
    assert_eq!(
        session.ping().expect("pre-launch ping"),
        (102, PROTOCOL_VERSION)
    );
    assert!(matches!(
        session.launch_companion("ext-a", CompanionAction::OpenReview, None, None, None),
        Err(IpcError::Io(_))
    ));
    assert_eq!(mutating_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        session.ping().expect("post-launch recovery ping"),
        (202, PROTOCOL_VERSION)
    );

    // Case 3: ReportReady
    let mut session = client.connect_session().expect("connect session 3");
    assert_eq!(
        session.ping().expect("pre-ready ping"),
        (103, PROTOCOL_VERSION)
    );
    assert!(matches!(
        session.report_ready("ext-a", "0.1.0"),
        Err(IpcError::Io(_))
    ));
    assert_eq!(mutating_calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        session.ping().expect("post-ready recovery ping"),
        (203, PROTOCOL_VERSION)
    );

    server.join().expect("server thread finished");
}

#[test]
fn companion_session_reconnects_before_write_when_cached_stream_is_already_closed() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "cccccccccccccccccccccccccccccccc".to_string();
    let (closed_tx, closed_rx) = mpsc::channel::<()>();
    let trigger_calls = Arc::new(AtomicUsize::new(0));
    let trigger_calls_bg = Arc::clone(&trigger_calls);

    let server = thread::spawn(move || {
        // Connection 1: handle Ping, then immediately close the socket cleanly.
        let (mut s1, _) = listener.accept().unwrap();
        let env: CompanionEnvelopeReq = read_json_frame(&mut s1).unwrap();
        assert_eq!(env.request, CompanionRequest::Ping);
        write_json_frame(
            &mut s1,
            &CompanionResponse::Pong {
                pid: 1,
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = s1.shutdown(Shutdown::Both);
        drop(s1);
        let _ = closed_tx.send(());

        // Connection 2: client detects EOF before writing and sends TriggerManualClip once.
        let (mut s2, _) = listener.accept().unwrap();
        let env2: CompanionEnvelopeReq = read_json_frame(&mut s2).unwrap();
        assert!(matches!(
            env2.request,
            CompanionRequest::TriggerManualClip { .. }
        ));
        trigger_calls_bg.fetch_add(1, Ordering::SeqCst);
        write_json_frame(&mut s2, &CompanionResponse::ClipTriggered { queued: true }).unwrap();
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));
    let mut session = client.connect_session().expect("connect session");
    assert_eq!(session.ping().expect("initial ping"), (1, PROTOCOL_VERSION));
    closed_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("server closed conn 1");

    let queued = session
        .trigger_manual_clip(Some(15), None)
        .expect("pre-write probe reconnects cleanly");
    assert!(queued);
    assert_eq!(trigger_calls.load(Ordering::SeqCst), 1);

    server.join().expect("server thread finished");
}

#[test]
fn companion_session_retries_idempotent_rpcs_on_post_write_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "dddddddddddddddddddddddddddddddd".to_string();

    let server = thread::spawn(move || {
        // For each of the 4 remaining idempotent RPCs (Ping is covered above), drop connection 1
        // after reading the request and verify connection 2 receives the transparent retry.
        for case_idx in 0..4_u32 {
            let (mut s1, _) = listener.accept().unwrap();
            let first: CompanionEnvelopeReq = read_json_frame(&mut s1).unwrap();
            let _ = s1.shutdown(Shutdown::Both);
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let retried: CompanionEnvelopeReq = read_json_frame(&mut s2).unwrap();
            assert_eq!(
                first, retried,
                "case {case_idx} must retry identical request"
            );
            let resp = match retried.request {
                CompanionRequest::Hello { .. } => CompanionResponse::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    app_version: "0.1.0".into(),
                    install_flavor: InstallFlavor::Oss,
                    pid: 42,
                    capabilities: vec![],
                },
                CompanionRequest::ListClips { .. } => CompanionResponse::ClipList {
                    clips: vec![],
                    total: 0,
                },
                CompanionRequest::GetClipMeta { .. } => CompanionResponse::ClipMeta {
                    clip_path: PathBuf::from("C:\\Clips\\x.mp4"),
                    sidecar: Box::new(ClipSidecar::default()),
                },
                CompanionRequest::PublishPlayhead { .. } => CompanionResponse::Ok,
                other => panic!("unexpected idempotent RPC: {other:?}"),
            };
            write_json_frame(&mut s2, &resp).unwrap();
        }
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));

    let mut s = client.connect_session().unwrap();
    assert_eq!(s.hello("ext", "0.1.0").unwrap().pid, 42);

    let mut s = client.connect_session().unwrap();
    assert_eq!(s.list_clips(Some(5), Some(0)).unwrap().1, 0);

    let mut s = client.connect_session().unwrap();
    assert_eq!(
        s.get_clip_meta("x").unwrap().0,
        PathBuf::from("C:\\Clips\\x.mp4")
    );

    let mut s = client.connect_session().unwrap();
    s.publish_playhead("x", PathBuf::from("C:\\Clips\\x.mp4"), 100, true)
        .unwrap();

    server.join().expect("server thread finished");
}

#[test]
fn companion_session_drops_upgraded_stream_after_subscribe_events_request() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let token = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = Arc::clone(&accepts);

    let server = thread::spawn(move || {
        // Connection 1: serve Ping, then upgrade to a one-way event stream and immediately push
        // an Event frame without ever reading another RPC from this socket.
        let (mut s1, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        let ping_env: CompanionEnvelopeReq = read_json_frame(&mut s1).unwrap();
        assert_eq!(ping_env.request, CompanionRequest::Ping);
        write_json_frame(
            &mut s1,
            &CompanionResponse::Pong {
                pid: 10,
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();

        let sub_env: CompanionEnvelopeReq = read_json_frame(&mut s1).unwrap();
        assert!(matches!(
            sub_env.request,
            CompanionRequest::SubscribeEvents { .. }
        ));
        write_json_frame(
            &mut s1,
            &CompanionResponse::Subscribed {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = write_json_frame(
            &mut s1,
            &CompanionResponse::Event {
                seq: 1,
                event: CompanionEvent::PlayheadTick {
                    clip_id: "upgrade-test".into(),
                    clip_path: PathBuf::from("C:\\Clips\\upgrade-test.mp4"),
                    position_ms: 500,
                    playing: true,
                },
            },
        );

        // Connection 2: subsequent RPCs on the same CompanionSession must open a fresh stream.
        let (mut s2, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        let ping2: CompanionEnvelopeReq = read_json_frame(&mut s2).unwrap();
        assert_eq!(ping2.request, CompanionRequest::Ping);
        write_json_frame(
            &mut s2,
            &CompanionResponse::Pong {
                pid: 20,
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();

        let trigger: CompanionEnvelopeReq = read_json_frame(&mut s2).unwrap();
        assert!(matches!(
            trigger.request,
            CompanionRequest::TriggerManualClip { .. }
        ));
        write_json_frame(&mut s2, &CompanionResponse::ClipTriggered { queued: true }).unwrap();
        drop(s1);
    });

    let client = CompanionClient::new(port, token).with_timeout(Duration::from_secs(2));
    let mut session = client.connect_session().expect("connect session");

    assert_eq!(session.ping().expect("ping 1"), (10, PROTOCOL_VERSION));
    assert_eq!(
        session
            .request(CompanionRequest::SubscribeEvents { filter: vec![] })
            .expect("subscribe request"),
        CompanionResponse::Subscribed {
            protocol_version: PROTOCOL_VERSION,
        }
    );
    assert_eq!(
        session
            .ping()
            .expect("subsequent ping must not reuse upgraded event stream"),
        (20, PROTOCOL_VERSION)
    );
    assert!(
        session
            .trigger_manual_clip(Some(10), None)
            .expect("subsequent trigger_manual_clip reuses fresh RPC stream")
    );
    assert_eq!(accepts.load(Ordering::SeqCst), 2);

    server.join().expect("server thread finished");
}
