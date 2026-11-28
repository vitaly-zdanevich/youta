//! Startup local media file playback opens Local, plays immediately, and attaches folder continuation.

use super::*;

fn startup_fixture(
    saved_screen: StoredScreen,
) -> (
    tempfile::TempDir,
    AppController,
    Arc<Mutex<MockPlaybackState>>,
    Receiver<LocalBrowseRequest>,
    Sender<LocalBrowseResponse>,
) {
    let temporary = crate::test_support::canonical_tempdir("Startup Local File 音楽");
    let mut config = Config::for_dir(temporary.path().join("config"));
    config.ui.show_local_folder_sizes = false;
    config.providers.ffprobe_executable = temporary.path().join("no-ffprobe");
    let store = StateStore::open_in_memory().expect("in-memory state store");
    store
        .save_session(
            &SessionState {
                screen: saved_screen,
                ..SessionState::default()
            },
            1,
        )
        .expect("seed restored screen");
    let (factory, state, _, _) = mock_playback_factory([], []);
    let mut controller = AppController::new(config, store, None, Some(factory));
    controller.shutdown_local_browse_worker();
    let (requests, captured) = unbounded();
    let (responses, received) = unbounded();
    controller.local_browse_requests = Some(requests);
    controller.local_browse_responses = received;
    (temporary, controller, state, captured, responses)
}

#[test]
fn play_local_file_switches_to_local_starts_playback_and_attaches_folder_autoplay() {
    let (temporary, mut controller, state, captured, responses) =
        startup_fixture(StoredScreen::Search);
    let album = temporary.path().join("album");
    std::fs::create_dir(&album).expect("album directory");
    let first = album.join("01 first.mp3");
    let second = album.join("02 second.mp3");
    std::fs::write(&first, b"mock mp3 first").expect("first track");
    std::fs::write(&second, b"mock mp3 second").expect("second track");

    controller
        .play_local_file(&first)
        .expect("startup local file accepted");

    assert_eq!(controller.view.screen, Screen::Local);
    assert_eq!(controller.view.playing_screen, Some(Screen::Local));
    assert_eq!(controller.playback_phase, PlaybackPhase::Loading);
    assert_eq!(controller.current_media, Some(local_media_id(&first)));
    assert_eq!(state.lock().unwrap().played.len(), 1);
    assert_eq!(
        state.lock().unwrap().played[0].location,
        url::Url::from_file_path(&first).unwrap().to_string()
    );

    let LocalBrowseRequest::Browse {
        generation,
        directory,
        preferred_child,
        ..
    } = captured.try_recv().expect("single parent browse request")
    else {
        panic!("expected a Local browse request");
    };
    assert_eq!(directory, album);
    assert_eq!(preferred_child, Some(first.clone()));
    assert!(
        captured.try_recv().is_err(),
        "startup local file must not browse an unrelated default folder first"
    );

    let listing = crate::local_browser::list_local_directory_with_preferred_child(
        &album,
        crate::local_browser::LocalBrowseLimits::default(),
        Some(&first),
    )
    .expect("directory listing");
    responses
        .send(LocalBrowseResponse::Browse {
            generation,
            result: Ok(listing),
        })
        .expect("deliver directory listing");
    controller.drain_local_browse_responses(true);

    let selected_index = controller.local_entry_index().expect("selected entry");
    assert_eq!(
        controller.local_listing.as_ref().unwrap().entries[selected_index].path,
        first
    );
    assert_eq!(
        controller.current_autoplay_origin,
        Some(AutoplayOrigin::LocalBrowser {
            directory: album,
            entries: vec![first.clone(), second].into(),
            index: 0,
        })
    );

    // Pressing Enter on the already-loading startup track toggles pause without reloading.
    state.lock().unwrap().commands.clear();
    controller.activate_local_browser_selection();
    assert_eq!(state.lock().unwrap().commands, [PlayerCommand::TogglePause]);
    assert_eq!(state.lock().unwrap().played.len(), 1);
}

#[test]
fn play_local_file_supports_audio_video_and_tracker_files_and_resumes_saved_position() {
    for extension in ["mp3", "mp4", "mod"] {
        let (temporary, mut controller, state, _, _) = startup_fixture(StoredScreen::Radio);
        let path = temporary.path().join(format!("clip.{extension}"));
        std::fs::write(&path, b"mock media").expect("media fixture");
        let mut progress = PlaybackProgress::new(local_media_id(&path), Some(300), 1_700_000_000);
        progress.record_position(95, 1_700_000_010);
        controller
            .store
            .upsert_progress(&progress)
            .expect("seed saved progress");

        controller
            .play_local_file(&path)
            .expect("playable media starts");

        let played = &state.lock().unwrap().played;
        assert_eq!(played.len(), 1);
        assert_eq!(
            played[0].location,
            url::Url::from_file_path(&path).unwrap().to_string()
        );
        assert_eq!(
            played[0].start_at,
            Duration::from_secs(
                progress
                    .resume_position_with_rewind(controller.config.playback.resume_rewind_seconds)
            )
        );
    }
}

#[test]
fn play_local_file_rejects_invalid_targets_without_changing_screen_or_playback() {
    let (temporary, mut controller, state, captured, _) = startup_fixture(StoredScreen::Search);
    let missing = temporary.path().join("missing.mp3");
    let directory = temporary.path().join("folder.mp3");
    std::fs::create_dir(&directory).expect("directory fixture");
    let text = temporary.path().join("notes.txt");
    std::fs::write(&text, b"plain text").expect("text fixture");

    for invalid in [missing, directory, text] {
        assert!(controller.play_local_file(&invalid).is_err());
        assert_eq!(controller.view.screen, Screen::Search);
        assert_eq!(controller.playback_phase, PlaybackPhase::Idle);
        assert!(state.lock().unwrap().played.is_empty());
        assert!(captured.try_recv().is_err());
    }
}

#[test]
fn play_local_file_does_not_overwrite_autoplay_after_user_starts_another_track() {
    let (temporary, mut controller, _, captured, responses) = startup_fixture(StoredScreen::Search);
    let album = temporary.path().join("album");
    std::fs::create_dir(&album).expect("album directory");
    let first = album.join("01 first.mp3");
    let other = temporary.path().join("other.mp3");
    std::fs::write(&first, b"first").expect("first track");
    std::fs::write(&other, b"other").expect("other track");

    controller.play_local_file(&first).expect("startup play");
    let LocalBrowseRequest::Browse { generation, .. } = captured.try_recv().expect("browse") else {
        panic!("expected browse request");
    };

    let replacement =
        queue_item_from_local(&local_media_item_stub(other.clone(), Some(5))).expect("queue item");
    controller.play_queue_item(replacement, false);
    assert_eq!(controller.current_media, Some(local_media_id(&other)));

    let listing = crate::local_browser::list_local_directory(
        &album,
        crate::local_browser::LocalBrowseLimits::default(),
    )
    .expect("album listing");
    responses
        .send(LocalBrowseResponse::Browse {
            generation,
            result: Ok(listing),
        })
        .expect("deliver delayed startup listing");
    controller.drain_local_browse_responses(true);

    assert_eq!(controller.current_media, Some(local_media_id(&other)));
    assert_eq!(
        controller.current_autoplay_origin, None,
        "a delayed startup folder listing must not attach to a different active track"
    );
}
