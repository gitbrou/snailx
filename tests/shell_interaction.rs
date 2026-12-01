use std::cell::Cell;
use std::rc::Rc;

use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, PhysicalSize, SharedString, VecModel,
};

slint::include_modules!();

struct Preview(Rc<MinimalSoftwareWindow>);

impl Platform for Preview {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn move_to(ui: &AppWindow, x: f32, y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    click_with(ui, x, y, PointerEventButton::Left);
}

fn click_with(ui: &AppWindow, x: f32, y: f32, button: PointerEventButton) {
    move_to(ui, x, y);
    let position = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

fn save_snapshot(ui: &AppWindow, file: &str) {
    if std::env::var_os("MUSICM_UI_SNAPSHOTS").is_some() {
        let pixels = ui.window().take_snapshot().unwrap();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(file);
        image::save_buffer(
            path,
            pixels.as_bytes(),
            pixels.width(),
            pixels.height(),
            image::ColorType::Rgba8,
        )
        .unwrap();
    }
}

#[test]
fn player_like_checks_the_current_track_and_pending_request() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    let clicks = Rc::new(Cell::new(0));
    let count = clicks.clone();
    ui.on_toggle_now_like(move || count.set(count.get() + 1));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    click(&ui, 210.0, 764.0);
    assert_eq!(clicks.get(), 0);
    ui.set_now_title("Трек".into());
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "player-like-preview.png");
    click(&ui, 210.0, 764.0);
    assert_eq!(clicks.get(), 1);
    ui.set_like_busy(true);
    click(&ui, 210.0, 764.0);
    assert_eq!(clicks.get(), 1);
    ui.set_like_busy(false);
    ui.set_now_liked(true);
    save_snapshot(&ui, "player-liked-preview.png");
    click(&ui, 210.0, 764.0);
    assert_eq!(clicks.get(), 2);
}

#[test]
fn playback_controls_remain_interactive_above_the_player() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.set_signed_in(true);
    ui.set_tracks(ModelRc::new(VecModel::from(
        ["Первый трек", "Второй трек", "Третий трек"]
            .map(|title| TrackRow {
                title: title.into(),
                artist: "Исполнитель".into(),
                duration: "3:40".into(),
                has_album: true,
                has_artists: false,
                saved: true,
                disliked: false,
                skipped_artist: false,
                selected: false,
                cover: slint::Image::default(),
            })
            .to_vec(),
    )));
    ui.set_now_title("Первый трек".into());
    ui.set_now_artist("Исполнитель".into());
    ui.set_progress(0.45);
    ui.set_track_time("1:39".into());
    ui.set_track_length("3:40".into());
    ui.set_now_has_album(true);
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));

    let value = Rc::new(Cell::new(0.0));
    let received = value.clone();
    ui.on_seek(move |position| received.set(position));
    let mode_cycles = Rc::new(Cell::new(0));
    let received = mode_cycles.clone();
    ui.on_cycle_repeat(move || received.set(received.get() + 1));
    click(&ui, 24.0, 24.0);
    click(&ui, 552.0, 762.0);
    assert_eq!(mode_cycles.get(), 1);
    move_to(&ui, 400.0, 740.0);
    click(&ui, 400.0, 697.0);
    assert!(
        value.get() > 0.1 && value.get() < 0.9,
        "seek callback: {}",
        value.get()
    );
    click(&ui, 726.0, 765.0);
    click(&ui, 681.0, 714.0);
    assert!(
        ui.get_volume() < 0.4,
        "volume callback: {}",
        ui.get_volume()
    );
    click(&ui, 1100.0, 550.0);
    click(&ui, 1116.0, 765.0);
    assert!(ui.get_queue_open());
    let window_handle = ui.as_weak();
    ui.on_toggle_broadcast(move || {
        let ui = window_handle.unwrap();
        ui.set_broadcast_active(!ui.get_broadcast_active());
    });
    assert!(!ui.get_broadcast_active());
    click(&ui, 1154.0, 765.0);
    assert!(ui.get_broadcast_active());
    click(&ui, 1154.0, 765.0);
    assert!(!ui.get_broadcast_active());
    let lyric = Rc::new(Cell::new(None));
    let received = lyric.clone();
    ui.on_seek_lyric(move |row| received.set(Some(row)));
    ui.set_queue_open(false);
    ui.set_lyrics_open(true);
    ui.set_lyrics_timed(true);
    ui.set_lyrics_rows(ModelRc::new(VecModel::from(vec!["Строка текста".into()])));
    click(&ui, 100.0, 104.0);
    assert_eq!(lyric.get(), Some(0));
    save_snapshot(&ui, "lyrics-close-preview.png");
    let window_handle = ui.as_weak();
    ui.on_toggle_lyrics(move || window_handle.unwrap().set_lyrics_open(false));
    click(&ui, 38.0, 38.0);
    assert!(!ui.get_lyrics_open());
}

#[test]
fn track_view_limits_artwork_requests_and_opens_the_playlist_picker() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    let viewport = Rc::new(Cell::new((0, 0)));
    let reported = viewport.clone();
    ui.on_tracks_visible(move |first, last| reported.set((first, last)));
    ui.set_signed_in(true);
    ui.set_tracks(ModelRc::new(VecModel::from(
        (0..100)
            .map(|index| TrackRow {
                title: format!("Трек {}", index + 1).into(),
                artist: "Исполнитель".into(),
                duration: "3:40".into(),
                has_album: true,
                has_artists: false,
                saved: true,
                disliked: false,
                skipped_artist: false,
                selected: false,
                cover: slint::Image::default(),
            })
            .collect::<Vec<_>>(),
    )));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    let (first, last) = viewport.get();
    assert_eq!(first, 0);
    assert!(last > 0 && last <= 14, "visible range: {first}..{last}");

    let opened = Rc::new(Cell::new(None));
    let selected_track = opened.clone();
    let window_handle = ui.as_weak();
    ui.on_pick_playlist(move |index| {
        selected_track.set(Some(index));
        let ui = window_handle.unwrap();
        ui.set_picker_rows(ModelRc::new(VecModel::from(vec!["Плейлист".into()])));
        ui.set_picker_open(true);
    });
    let selected = Rc::new(Cell::new(None));
    let selected_list = selected.clone();
    ui.on_picker_add(move |index| selected_list.set(Some(index)));
    let position = LogicalPosition::new(400.0, 175.0);
    click_with(&ui, 400.0, 175.0, PointerEventButton::Right);
    save_snapshot(&ui, "track-actions-preview.png");
    click(&ui, 1110.0, 104.0);
    assert_eq!(opened.get(), Some(1));
    click(&ui, 540.0, 305.0);
    assert_eq!(selected.get(), Some(0));

    ui.set_picker_open(false);
    let similar = Rc::new(Cell::new(None));
    let requested_track = similar.clone();
    ui.on_open_similar_tracks(move |index| requested_track.set(Some(index)));
    click_with(&ui, 400.0, 175.0, PointerEventButton::Right);
    click(&ui, 1110.0, 24.0);
    assert_eq!(similar.get(), Some(1));

    let removal = Rc::new(Cell::new(None));
    let requested_removal = removal.clone();
    ui.on_remove_track(move |index| requested_removal.set(Some(index)));
    ui.set_can_remove_playlist_track(true);
    click_with(&ui, 400.0, 235.0, PointerEventButton::Right);
    click(&ui, 1110.0, 64.0);
    assert_eq!(removal.get(), Some(2));

    for _ in 0..12 {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -150.0,
        });
    }
    ui.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    let (first, last) = viewport.get();
    assert!(
        first > 0 && last - first <= 16,
        "visible range: {first}..{last}"
    );
}

#[test]
fn select_all_in_search_allows_backspace_or_delete_to_clear_the_query() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(2);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    click(&ui, 200.0, 40.0);
    let ctrl = slint::platform::Key::Control;
    for shortcut in ["a", "ф", "Ф", "\u{1}"] {
        for key in [
            slint::platform::Key::Backspace,
            slint::platform::Key::Delete,
        ] {
            ui.set_search_query("Снег и музыка 🎵".into());
            for text in [ctrl.into(), shortcut.into()] {
                ui.window().dispatch_event(WindowEvent::KeyPressed { text });
            }
            for text in [shortcut.into(), ctrl.into()] {
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            }
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            assert!(ui.get_search_query().is_empty(), "shortcut {shortcut:?}");
        }
    }
}

#[test]
fn search_tabs_send_the_current_query_and_open_collection_cards() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(2);
    ui.set_search_query("Запрос".into());
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    let search = Rc::new(std::cell::RefCell::new(None));
    let submitted = search.clone();
    let weak_ui = ui.as_weak();
    ui.on_search(move |query, category| {
        submitted.replace(Some((query.to_string(), category)));
        weak_ui.unwrap().set_page(match category {
            1 => 11,
            2 => 12,
            _ => 2,
        });
    });
    click(&ui, 200.0, 140.0);
    assert_eq!(search.borrow().as_ref(), Some(&("Запрос".to_string(), 1)));

    ui.set_playlists(ModelRc::new(VecModel::from(vec![PlaylistRow {
        title: "Альбом".into(),
        subtitle: "Исполнитель".into(),
        year: "2024".into(),
        cover: slint::Image::default(),
    }])));
    let selected = Rc::new(Cell::new(None));
    let opened = selected.clone();
    ui.on_open_playlist(move |index| opened.set(Some(index)));
    click(&ui, 150.0, 240.0);
    assert_eq!(selected.get(), Some(0));
    click(&ui, 85.0, 140.0);
    assert_eq!(search.borrow().as_ref(), Some(&("Запрос".to_string(), 0)));
    click(&ui, 320.0, 140.0);
    assert_eq!(search.borrow().as_ref(), Some(&("Запрос".to_string(), 2)));
    ui.set_artists(ModelRc::new(VecModel::from(vec![ArtistRow {
        name: "Исполнитель".into(),
        cover: slint::Image::default(),
    }])));
    let selected = Rc::new(Cell::new(None));
    let opened = selected.clone();
    ui.on_open_artist(move |index| opened.set(Some(index)));
    click(&ui, 150.0, 185.0);
    assert_eq!(selected.get(), Some(0));
}

#[test]
fn artist_names_open_credits_without_playing_the_row() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_now_title("Трек в плеере".into());
    ui.set_now_artist("Исполнитель".into());
    ui.set_tracks(ModelRc::new(VecModel::from(vec![TrackRow {
        title: "Трек в списке".into(),
        artist: "Исполнитель".into(),
        ..Default::default()
    }])));
    let opened = Rc::new(Cell::new(None));
    let selected = opened.clone();
    ui.on_open_track_artists(move |index| selected.set(Some(index)));
    let played = Rc::new(Cell::new(None));
    let selected = played.clone();
    ui.on_play(move |index| selected.set(Some(index)));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "artist-links-preview.png");
    click(&ui, 150.0, 123.0);
    assert_eq!(opened.take(), Some(0));
    assert_eq!(played.get(), None);
    click(&ui, 150.0, 104.0);
    assert_eq!(played.take(), Some(0));
    click(&ui, 91.0, 773.0);
    assert_eq!(opened.get(), Some(-1));
}

#[test]
fn player_menu_can_open_a_featured_artist() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_now_title("Трек".into());
    ui.set_now_has_artists(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));

    let opened = Rc::new(Cell::new(None));
    let requested = opened.clone();
    let weak_ui = ui.as_weak();
    ui.on_open_track_artists(move |index| {
        requested.set(Some(index));
        weak_ui
            .unwrap()
            .set_artist_choices(ModelRc::new(VecModel::from(vec![
                "Основной исполнитель".into(),
                "Приглашённый исполнитель".into(),
            ])));
    });
    let artist = Rc::new(Cell::new(None));
    let selected = artist.clone();
    ui.on_choose_track_artist(move |index| selected.set(Some(index)));
    click(&ui, 1192.0, 765.0);
    click(&ui, 1080.0, 555.0);
    assert_eq!(opened.get(), Some(-1));
    click(&ui, 540.0, 426.0);
    assert_eq!(artist.get(), Some(1));
}

#[test]
fn account_picker_switches_by_id_and_requires_confirmation_to_remove() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_accounts_open(true);
    ui.set_accounts(ModelRc::new(VecModel::from(vec![
        AccountRow {
            id: "11".into(),
            name: "Первый аккаунт".into(),
            active: true,
        },
        AccountRow {
            id: "22".into(),
            name: "Второй аккаунт".into(),
            active: false,
        },
    ])));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));

    let switched = Rc::new(Cell::new(SharedString::default()));
    let requested = switched.clone();
    ui.on_switch_account(move |id| requested.set(id));
    let forgotten = Rc::new(Cell::new(SharedString::default()));
    let requested = forgotten.clone();
    ui.on_forget_account(move |id| requested.set(id));

    save_snapshot(&ui, "accounts-preview.png");
    click(&ui, 520.0, 291.0);
    assert!(switched.take().is_empty());
    click(&ui, 520.0, 335.0);
    assert_eq!(switched.take(), "22");
    click(&ui, 830.0, 335.0);
    assert!(forgotten.take().is_empty());
    ui.window().take_snapshot().unwrap();
    click(&ui, 816.0, 560.0);
    assert_eq!(forgotten.take(), "22");
}

#[test]
fn player_menu_dispatches_download_destinations_and_dislike() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_now_title("Трек".into());
    ui.set_has_download_folder(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let download = Rc::new(Cell::new(None));
    let request = download.clone();
    ui.on_download_track(move |index, reuse| request.set(Some((index, reuse))));
    let reaction = Rc::new(Cell::new(None));
    let request = reaction.clone();
    ui.on_toggle_track_dislike(move |index| request.set(Some(index)));

    click(&ui, 1192.0, 765.0);
    click(&ui, 1080.0, 675.0);
    assert_eq!(download.take(), Some((-1, false)));
    ui.window().take_snapshot().unwrap();
    click(&ui, 1192.0, 765.0);
    save_snapshot(&ui, "player-download-menu-preview.png");
    click(&ui, 1080.0, 715.0);
    assert_eq!(download.take(), Some((-1, true)));
    ui.window().take_snapshot().unwrap();
    click(&ui, 1192.0, 765.0);
    click(&ui, 1080.0, 635.0);
    assert_eq!(reaction.take(), Some(-1));
    ui.set_download_busy(true);
    ui.window().take_snapshot().unwrap();
    click(&ui, 1192.0, 765.0);
    click(&ui, 1080.0, 675.0);
    assert_eq!(download.take(), Some((-1, false)));
}

#[test]
fn track_list_selects_with_modifiers_and_downloads_selected_rows() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(8);
    ui.set_tracks(ModelRc::new(VecModel::from(
        (1..=4)
            .map(|i| TrackRow {
                title: format!("Трек {i}").into(),
                ..TrackRow::default()
            })
            .collect::<Vec<_>>(),
    )));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let selected = Rc::new(Cell::new(None));
    let requested = selected.clone();
    ui.on_toggle_track_selection(move |index, range| requested.set(Some((index, range))));
    let played = Rc::new(Cell::new(None));
    let requested = played.clone();
    ui.on_play(move |index| requested.set(Some(index)));
    let downloading = Rc::new(Cell::new(None));
    let requested = downloading.clone();
    ui.on_download_selection(move |reuse| requested.set(Some(reuse)));

    let click_with_key = |key: slint::platform::Key, y| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        click(&ui, 400.0, y);
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };
    click_with_key(slint::platform::Key::Control, 105.0);
    assert_eq!(selected.take(), Some((0, false)));
    click_with_key(slint::platform::Key::Shift, 225.0);
    assert_eq!(selected.take(), Some((2, true)));
    assert_eq!(played.get(), None);

    click(&ui, 1245.0, 40.0);
    assert!(ui.get_track_pick_mode());
    click(&ui, 400.0, 165.0);
    assert_eq!(selected.take(), Some((1, false)));
    ui.set_track_pick_mode(false);
    click(&ui, 400.0, 165.0);
    assert_eq!(played.get(), Some(1));

    let model = ui.get_tracks();
    for index in 0..3 {
        let mut row = model.row_data(index).unwrap();
        row.selected = true;
        model.set_row_data(index, row);
    }
    ui.set_selected_track_count(3);
    ui.set_has_download_folder(true);
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "track-selection-preview.png");
    click(&ui, 1140.0, 40.0);
    assert_eq!(downloading.take(), Some(false));

    click_with(&ui, 400.0, 225.0, PointerEventButton::Right);
    save_snapshot(&ui, "track-selection-menu-preview.png");
    click(&ui, 1120.0, 187.0);
    assert_eq!(downloading.take(), Some(true));

    let picking = Rc::new(Cell::new(0));
    let requested = picking.clone();
    let handle = ui.as_weak();
    ui.on_pick_playlist_for_selection(move || {
        requested.set(requested.get() + 1);
        let ui = handle.unwrap();
        ui.set_picker_track("Выбранные треки · 3".into());
        ui.set_picker_rows(ModelRc::new(VecModel::from(vec!["Плейлист".into()])));
        ui.set_picker_can_create(true);
        ui.set_picker_open(true);
    });
    let chosen = Rc::new(Cell::new(None));
    let requested = chosen.clone();
    ui.on_picker_add(move |index| requested.set(Some(index)));
    click(&ui, 990.0, 40.0);
    assert_eq!(picking.get(), 1);
    click(&ui, 540.0, 305.0);
    assert_eq!(chosen.get(), Some(0));
    ui.set_picker_open(false);

    click_with(&ui, 400.0, 225.0, PointerEventButton::Right);
    save_snapshot(&ui, "track-selection-playlist-menu-preview.png");
    click(&ui, 1120.0, 107.0);
    assert_eq!(picking.get(), 2);
    assert!(ui.get_picker_open());
    let handle = ui.as_weak();
    ui.on_picker_create(move || {
        let ui = handle.unwrap();
        ui.set_editor_track_count(3);
        ui.set_editor_mode(1);
    });
    save_snapshot(&ui, "selected-playlist-picker-preview.png");
    click(&ui, 680.0, 559.0);
    assert_eq!(ui.get_editor_mode(), 1);
    assert_eq!(ui.get_editor_track_count(), 3);
    save_snapshot(&ui, "create-playlist-from-selection-preview.png");
    ui.set_editor_mode(0);
    assert!(ui.get_picker_open());
    ui.set_picker_open(false);

    let library = Rc::new(Cell::new(false));
    let requested = library.clone();
    ui.on_add_selection_to_library(move || requested.set(true));
    click_with(&ui, 400.0, 225.0, PointerEventButton::Right);
    save_snapshot(&ui, "track-selection-library-menu-preview.png");
    click(&ui, 1120.0, 67.0);
    assert!(library.take());
    ui.set_like_busy(true);
    ui.window().take_snapshot().unwrap();
    click_with(&ui, 400.0, 225.0, PointerEventButton::Right);
    click(&ui, 1120.0, 67.0);
    assert!(!library.get());
    click(&ui, 420.0, 400.0);

    let cleared = Rc::new(Cell::new(false));
    let requested = cleared.clone();
    ui.on_clear_track_selection(move || requested.set(true));
    click(&ui, 1246.0, 40.0);
    assert!(cleared.get());
}

#[test]
fn selected_tracks_require_confirmation_in_playlists_and_the_library() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(3);
    ui.set_heading("Плейлист".into());
    ui.set_can_remove_playlist_track(true);
    ui.set_selected_track_count(3);
    ui.set_tracks(ModelRc::new(VecModel::from(
        (1..=3)
            .map(|index| TrackRow {
                title: format!("Трек {index}").into(),
                selected: true,
                ..TrackRow::default()
            })
            .collect::<Vec<_>>(),
    )));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));

    let handle = ui.as_weak();
    ui.on_remove_selected_tracks(move || {
        let ui = handle.unwrap();
        if ui.get_page() == 0 {
            ui.set_editor_title("«Моя музыка» · выбрано треков — 3".into());
            ui.set_editor_mode(8);
        } else {
            ui.set_editor_title("«Плейлист» · выбрано треков — 3".into());
            ui.set_editor_mode(6);
        }
    });
    let confirmed = Rc::new(Cell::new(false));
    let clicked = confirmed.clone();
    let handle = ui.as_weak();
    ui.on_confirm_track_removal(move || {
        clicked.set(true);
        let ui = handle.unwrap();
        ui.set_editor_title("Из «Плейлист» удалено 2 из 3".into());
        ui.set_editor_mode(7);
    });

    click_with(&ui, 400.0, 433.0, PointerEventButton::Right);
    save_snapshot(&ui, "playlist-removal-menu-preview.png");
    click(&ui, 1110.0, 315.0);
    assert_eq!(ui.get_editor_mode(), 6);
    assert!(!confirmed.get());
    save_snapshot(&ui, "playlist-removal-confirm-preview.png");
    click(&ui, 763.0, 439.0);
    assert!(confirmed.get());
    assert_eq!(ui.get_editor_mode(), 7);

    let closed = Rc::new(Cell::new(false));
    let clicked = closed.clone();
    let handle = ui.as_weak();
    ui.on_close_removal_result(move || {
        clicked.set(true);
        handle.unwrap().set_editor_mode(0);
    });
    save_snapshot(&ui, "playlist-removal-result-preview.png");
    click(&ui, 763.0, 439.0);
    assert!(closed.get());

    ui.set_page(0);
    ui.set_can_remove_playlist_track(false);
    confirmed.set(false);
    ui.window().take_snapshot().unwrap();
    click_with(&ui, 400.0, 225.0, PointerEventButton::Right);
    save_snapshot(&ui, "library-removal-menu-preview.png");
    click(&ui, 1110.0, 107.0);
    assert_eq!(ui.get_editor_mode(), 8);
    assert!(!confirmed.get());
    save_snapshot(&ui, "library-removal-confirm-preview.png");
    click(&ui, 763.0, 439.0);
    assert!(confirmed.get());
    assert_eq!(ui.get_editor_mode(), 7);
}

#[test]
fn playlist_generation_dispatches_the_editor_values() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(3);
    ui.set_heading("Исходный плейлист".into());
    ui.set_tracks(ModelRc::new(VecModel::from(vec![TrackRow {
        title: "Трек".into(),
        ..Default::default()
    }])));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let editor = ui.as_weak();
    ui.on_open_generator(move || {
        let ui = editor.unwrap();
        ui.set_editor_title("Новый плейлист".into());
        ui.set_editor_description("Описание".into());
        ui.set_editor_hidden(true);
        ui.set_generator_depth(65.0);
        ui.set_editor_mode(9);
    });
    let request = Rc::new(Cell::new(None));
    let capture = request.clone();
    ui.on_generate_playlist(move |title, description, hidden, depth| {
        capture.set(Some((
            title.to_string(),
            description.to_string(),
            hidden,
            depth,
        )));
    });
    ui.window().take_snapshot().unwrap();
    click(&ui, 677.0, 92.0);
    assert_eq!(ui.get_editor_mode(), 9);
    save_snapshot(&ui, "playlist-generator-preview.png");
    click(&ui, 754.0, 548.0);
    assert_eq!(
        request.take(),
        Some(("Новый плейлист".into(), "Описание".into(), true, 65))
    );
}

#[test]
fn playlist_header_downloads_and_cancels_from_the_status_row() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(3);
    ui.set_heading("Плейлист".into());
    ui.set_tracks(ModelRc::new(VecModel::from(vec![TrackRow {
        title: "Трек".into(),
        ..Default::default()
    }])));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let downloaded = Rc::new(Cell::new(false));
    let requested = downloaded.clone();
    ui.on_download_collection(move || requested.set(true));
    let cancelled = Rc::new(Cell::new(false));
    let requested = cancelled.clone();
    ui.on_cancel_download(move || requested.set(true));
    save_snapshot(&ui, "playlist-download-preview.png");
    click(&ui, 490.0, 92.0);
    assert!(downloaded.get());

    ui.set_download_busy(true);
    ui.set_download_status("Плейлист — 1 из 3".into());
    ui.window().take_snapshot().unwrap();
    click(&ui, 1220.0, 94.0);
    assert!(cancelled.get());

    ui.set_pending_downloads(ModelRc::new(VecModel::from(vec![
        "Следующий плейлист".into(),
        "Выбранные треки".into(),
    ])));
    ui.set_download_list_open(true);
    let removed = Rc::new(Cell::new(None));
    let requested = removed.clone();
    ui.on_remove_download(move |index| requested.set(Some(index)));
    save_snapshot(&ui, "download-queue-preview.png");
    click(&ui, 1240.0, 138.0);
    assert_eq!(removed.get(), Some(0));
}

#[test]
fn player_menu_can_toggle_skipping_an_artist() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_now_title("Трек".into());
    ui.set_now_artist("Исполнитель".into());
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let requested = Rc::new(Cell::new(None));
    let selected = requested.clone();
    ui.on_toggle_skip_artist(move |index| selected.set(Some(index)));

    click(&ui, 1192.0, 765.0);
    click(&ui, 1080.0, 675.0);
    assert_eq!(requested.take(), Some(-1));
    ui.set_now_skip_artist(true);
    ui.window().take_snapshot().unwrap();
    click(&ui, 1192.0, 765.0);
    save_snapshot(&ui, "skip-performer-menu-preview.png");
    click(&ui, 1080.0, 675.0);
    assert_eq!(requested.get(), Some(-1));
}

#[test]
fn tray_prompt_can_cancel_or_choose_to_hide() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_tray_prompt(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let choice = Rc::new(Cell::new(None));
    let selected = choice.clone();
    ui.on_tray_close_choice(move |hide| selected.set(Some(hide)));
    click(&ui, 603.0, 443.0);
    assert!(!ui.get_tray_prompt());
    assert_eq!(choice.get(), None);
    ui.set_tray_prompt(true);
    click(&ui, 786.0, 443.0);
    assert!(!ui.get_tray_prompt());
    assert_eq!(choice.get(), Some(true));
}

#[test]
fn home_shows_the_wave_and_opens_catalog_cards() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    let weak = ui.as_weak();
    ui.on_navigate(move |page| weak.unwrap().set_page(page));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    click(&ui, 25.0, 64.0);
    assert_eq!(ui.get_page(), 14);
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![HomeShelfRow {
        title: "Подборки".into(),
        kind: 1,
        offset: 0,
        extent: 314,
        selected: 0,
        actions: ModelRc::default(),
        cards: ModelRc::new(VecModel::from(vec![HomeCard {
            kind: 1,
            index: 5,
            title: "Плейлист".into(),
            subtitle: "VK".into(),
            description: "".into(),
            can_open: true,
            merch: MerchRowDetails::default(),
            concert: ConcertRowDetails::default(),
            cover: slint::Image::default(),
        }])),
    }])));
    save_snapshot(&ui, "home-preview.png");
    let mix = Rc::new(Cell::new(None));
    let chosen = mix.clone();
    ui.on_start_wave(move |own| chosen.set(Some(own)));
    click(&ui, 658.0, 117.0);
    assert_eq!(mix.get(), Some(false));
    let card = Rc::new(Cell::new(None));
    let chosen = card.clone();
    ui.on_home_card(move |kind, index| chosen.set(Some((kind, index))));
    click(&ui, 125.0, 450.0);
    assert_eq!(card.get(), Some((1, 5)));
}

#[test]
fn catalog_banner_selection_opens_the_active_item() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(15);
    ui.set_heading("Подборки".into());
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![HomeShelfRow {
        title: "Подборки".into(),
        kind: 4,
        offset: 0,
        extent: 510,
        selected: 0,
        actions: ModelRc::default(),
        cards: ModelRc::new(VecModel::from(
            ["Новые альбомы", "Новые исполнители"]
                .into_iter()
                .enumerate()
                .map(|(index, title)| HomeCard {
                    kind: 4,
                    index: index as i32,
                    title: title.into(),
                    subtitle: "".into(),
                    description: "".into(),
                    can_open: true,
                    merch: MerchRowDetails::default(),
                    concert: ConcertRowDetails::default(),
                    cover: slint::Image::default(),
                })
                .collect::<Vec<_>>(),
        )),
    }])));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let weak = ui.as_weak();
    ui.on_home_banner_selected(move |shelf, index| {
        let model = weak.unwrap().get_home_shelves();
        let mut row = model.row_data(shelf as usize).unwrap();
        row.selected = index;
        model.set_row_data(shelf as usize, row);
    });
    let opened = Rc::new(Cell::new(None));
    let result = opened.clone();
    ui.on_home_card(move |kind, index| result.set(Some((kind, index))));
    click(&ui, 328.0, 542.0);
    assert_eq!(ui.get_home_shelves().row_data(0).unwrap().selected, 1);
    save_snapshot(&ui, "catalog-banner-preview.png");
    click(&ui, 180.0, 445.0);
    assert_eq!(opened.get(), Some((4, 1)));
}

#[test]
fn home_block_shelves_render_texts_buttons_and_titles() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(15);
    ui.set_heading("Каталог".into());
    let card = |kind: i32, index: i32, title: &str, subtitle: &str, can_open: bool| HomeCard {
        kind,
        index,
        title: title.into(),
        subtitle: subtitle.into(),
        description: "".into(),
        can_open,
        merch: MerchRowDetails::default(),
        concert: ConcertRowDetails::default(),
        cover: slint::Image::default(),
    };
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![
        HomeShelfRow {
            title: "".into(),
            kind: 8,
            offset: 0,
            extent: 84,
            selected: 0,
            actions: ModelRc::default(),
            cards: ModelRc::new(VecModel::from(vec![card(
                8,
                0,
                "Заголовок",
                "Подзаголовок",
                true,
            )])),
        },
        HomeShelfRow {
            title: "".into(),
            kind: 9,
            offset: 84,
            extent: 21,
            selected: 0,
            actions: ModelRc::default(),
            cards: ModelRc::default(),
        },
        HomeShelfRow {
            title: "".into(),
            kind: 6,
            offset: 105,
            extent: 68,
            selected: 0,
            actions: ModelRc::default(),
            cards: ModelRc::new(VecModel::from(vec![card(
                6,
                1,
                "Текст объявления",
                "",
                false,
            )])),
        },
        HomeShelfRow {
            title: "".into(),
            kind: 7,
            offset: 173,
            extent: 75,
            selected: 0,
            actions: ModelRc::default(),
            cards: ModelRc::new(VecModel::from(vec![
                card(7, 2, "Кнопка", "", true),
                card(7, 3, "Ссылка", "", true),
            ])),
        },
        HomeShelfRow {
            title: "Чарт".into(),
            kind: 5,
            offset: 248,
            extent: 170,
            selected: 0,
            actions: ModelRc::default(),
            cards: ModelRc::new(VecModel::from(vec![
                card(5, 4, "Первый трек", "Исполнитель", true),
                card(5, 5, "Второй трек", "Исполнитель", true),
            ])),
        },
    ])));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    save_snapshot(&ui, "home-blocks-preview.png");
    let opened = Rc::new(Cell::new(None));
    let result = opened.clone();
    ui.on_home_card(move |kind, index| result.set(Some((kind, index))));
    click(&ui, 100.0, 95.0);
    assert_eq!(opened.get(), Some((8, 0)));
    click(&ui, 150.0, 285.0);
    assert_eq!(opened.get(), Some((7, 2)));
    click(&ui, 330.0, 285.0);
    assert_eq!(opened.get(), Some((7, 3)));
    click(&ui, 400.0, 395.0);
    assert_eq!(opened.get(), Some((5, 4)));
    click(&ui, 400.0, 455.0);
    assert_eq!(opened.get(), Some((5, 5)));
}

#[test]
fn artist_header_opens_the_full_track_list() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(13);
    ui.set_heading("Артист".into());
    let target = ui.as_weak();
    ui.on_open_artist_tracks(move || {
        let ui = target.unwrap();
        ui.set_page(18);
        ui.set_heading("Все треки".into());
        ui.set_tracks(ModelRc::new(VecModel::from(
            (1..=24)
                .map(|index| TrackRow {
                    title: format!("Трек {index}").into(),
                    artist: "Артист".into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        ui.set_more(true);
    });
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "artist-all-tracks-button-preview.png");
    click(&ui, 1215.0, 48.0);
    assert_eq!(ui.get_page(), 18);
    assert_eq!(ui.get_tracks().row_count(), 24);
    save_snapshot(&ui, "artist-all-tracks-preview.png");
}

#[test]
fn artist_page_renders_the_banner_and_its_action_buttons() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(13);
    ui.set_heading("Артист".into());
    ui.set_active_row(1);
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![
        HomeShelfRow {
            title: "".into(),
            kind: 10,
            offset: 0,
            extent: 468,
            selected: 0,
            actions: ModelRc::new(VecModel::from(vec![
                SharedString::from("Слушать всё"),
                SharedString::from("Подписаться"),
            ])),
            cards: ModelRc::new(VecModel::from(vec![HomeCard {
                kind: 10,
                index: 0,
                title: "Артист".into(),
                subtitle: "".into(),
                description: "".into(),
                can_open: false,
                merch: MerchRowDetails::default(),
                concert: ConcertRowDetails::default(),
                cover: slint::Image::default(),
            }])),
        },
        HomeShelfRow {
            kind: 8,
            offset: 468,
            extent: 56,
            cards: ModelRc::new(VecModel::from(vec![HomeCard {
                kind: 8,
                index: 2,
                title: "Популярное".into(),
                can_open: true,
                ..Default::default()
            }])),
            ..Default::default()
        },
        HomeShelfRow {
            title: "".into(),
            kind: 5,
            offset: 524,
            extent: 68,
            selected: 0,
            actions: ModelRc::default(),
            cards: ModelRc::new(VecModel::from(vec![HomeCard {
                kind: 5,
                index: 1,
                title: "Трек".into(),
                subtitle: "Артист".into(),
                description: "".into(),
                can_open: true,
                merch: MerchRowDetails::default(),
                concert: ConcertRowDetails::default(),
                cover: slint::Image::default(),
            }])),
        },
    ])));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    save_snapshot(&ui, "artist-page-preview.png");
    let action = Rc::new(Cell::new(None));
    let chosen = action.clone();
    ui.on_home_action(move |shelf, index| chosen.set(Some((shelf, index))));
    let opened = Rc::new(Cell::new(None));
    let result = opened.clone();
    ui.on_home_card(move |kind, index| result.set(Some((kind, index))));
    // Сам баннер не ведёт по клику — действие выполняют только кнопки.
    click(&ui, 400.0, 200.0);
    assert_eq!(opened.get(), None);
    click(&ui, 150.0, 480.0);
    assert_eq!(action.get(), Some((0, 0)));
    click(&ui, 350.0, 480.0);
    assert_eq!(action.get(), Some((0, 1)));
    click(&ui, 900.0, 568.0);
    assert_eq!(opened.get(), None);
    click(&ui, 150.0, 568.0);
    assert_eq!(opened.take(), Some((8, 2)));
    let artist = Rc::new(Cell::new(None));
    let result = artist.clone();
    ui.on_open_track_artists(move |index| result.set(Some(index)));
    click(&ui, 147.0, 646.0);
    assert_eq!(artist.get(), Some(1));
    assert_eq!(opened.get(), None);
    click(&ui, 300.0, 635.0);
    assert_eq!(opened.get(), Some((5, 1)));
}

#[test]
fn video_shelf_opens_available_cards_only() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(13);
    ui.set_heading("Артист".into());
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![HomeShelfRow {
        title: "Клипы".into(),
        kind: 21,
        extent: 288,
        cards: ModelRc::new(VecModel::from(vec![
            HomeCard {
                kind: 21,
                index: 1,
                title: "Клип".into(),
                subtitle: "Артист".into(),
                description: "Рок".into(),
                can_open: true,
                ..Default::default()
            },
            HomeCard {
                kind: 21,
                index: 2,
                title: "Другой клип".into(),
                ..Default::default()
            },
        ])),
        ..Default::default()
    }])));
    let chosen = Rc::new(Cell::new(None));
    let result = chosen.clone();
    ui.on_home_card(move |kind, index| result.set(Some((kind, index))));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "catalog-videos-preview.png");
    click(&ui, 225.0, 202.0);
    assert_eq!(chosen.take(), Some((21, 1)));
    click(&ui, 510.0, 202.0);
    assert_eq!(chosen.get(), None);
}

#[test]
fn search_navigation_shows_landing_and_selects_a_suggestion() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(14);
    let target = ui.as_weak();
    ui.on_navigate(move |page| {
        assert_eq!(page, 16);
        let ui = target.unwrap();
        ui.set_page(page);
        ui.set_heading("Поиск".into());
    });
    let result = Rc::new(Cell::new(None));
    let chosen = result.clone();
    ui.on_home_card(move |kind, index| chosen.set(Some((kind, index))));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    click(&ui, 24.0, 344.0);
    assert_eq!(ui.get_page(), 16);
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![HomeShelfRow {
        kind: 18,
        extent: 60,
        cards: ModelRc::new(VecModel::from(vec![HomeCard {
            kind: 18,
            index: 5,
            title: "Джаз".into(),
            subtitle: "Жанр".into(),
            can_open: true,
            ..Default::default()
        }])),
        ..Default::default()
    }])));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "search-suggestions-preview.png");
    click(&ui, 145.0, 150.0);
    assert_eq!(result.get(), Some((18, 5)));
}

#[test]
fn community_button_and_owner_card_open_their_own_profiles() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(15);
    ui.set_heading("Каталог".into());
    let shelf = |kind, index, offset, title: &str, subtitle: &str| HomeShelfRow {
        kind,
        offset,
        extent: 146,
        cards: ModelRc::new(VecModel::from(vec![HomeCard {
            kind,
            index,
            title: title.into(),
            subtitle: subtitle.into(),
            can_open: true,
            ..Default::default()
        }])),
        ..Default::default()
    };
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![
        shelf(16, 4, 0, "Джаз", "42 подписчиков"),
        shelf(17, 8, 146, "Студия", "Музыка"),
    ])));
    let chosen = Rc::new(Cell::new(None));
    let result = chosen.clone();
    ui.on_home_card(move |kind, index| result.set(Some((kind, index))));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "catalog-profiles-preview.png");
    click(&ui, 275.0, 156.0);
    assert_eq!(chosen.take(), Some((16, 4)));
    click(&ui, 275.0, 290.0);
    assert_eq!(chosen.take(), Some((17, 8)));
}

#[test]
fn merch_card_opens_product_and_handles_favorites_separately() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(15);
    ui.set_heading("Мерч".into());
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![HomeShelfRow {
        title: "Мерч".into(),
        kind: 14,
        extent: 314,
        cards: ModelRc::new(VecModel::from(vec![HomeCard {
            kind: 14,
            index: 3,
            title: "Винил".into(),
            subtitle: "1 499 ₽".into(),
            description: "Лимитированное издание".into(),
            can_open: true,
            merch: MerchRowDetails {
                available: true,
                ..Default::default()
            },
            ..Default::default()
        }])),
        ..Default::default()
    }])));
    let opened = Rc::new(Cell::new(None));
    let result = opened.clone();
    ui.on_home_card(move |kind, index| result.set(Some((kind, index))));
    let favorite = Rc::new(Cell::new(None));
    let result = favorite.clone();
    ui.on_home_merch_favorite(move |index| result.set(Some(index)));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "merch-preview.png");
    click(&ui, 130.0, 330.0);
    assert_eq!(opened.take(), Some((14, 3)));
    click(&ui, 237.0, 165.0);
    assert_eq!(favorite.get(), Some(3));
    assert_eq!(opened.get(), None);
}

#[test]
fn concert_card_opens_details_and_tickets_separately() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(15);
    ui.set_heading("Афиша".into());
    ui.set_home_shelves(ModelRc::new(VecModel::from(vec![HomeShelfRow {
        title: "Концерты".into(),
        kind: 12,
        extent: 181,
        cards: ModelRc::new(VecModel::from(vec![HomeCard {
            kind: 12,
            index: 3,
            title: "Концерт".into(),
            subtitle: "Клуб".into(),
            description: "Москва • 24 ноября 2026".into(),
            can_open: true,
            concert: ConcertRowDetails {
                date_badge: "24\nНОЯ".into(),
                price: "от 990 ₽".into(),
                purchase_label: "Билеты".into(),
                can_purchase: true,
            },
            ..Default::default()
        }])),
        ..Default::default()
    }])));
    let card = Rc::new(Cell::new(None));
    let opened = card.clone();
    ui.on_home_card(move |kind, index| opened.set(Some((kind, index))));
    let purchase = Rc::new(Cell::new(None));
    let selected = purchase.clone();
    ui.on_home_concert_purchase(move |index| selected.set(Some(index)));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "concerts-preview.png");
    click(&ui, 275.0, 168.0);
    assert_eq!(card.take(), Some((12, 3)));
    assert_eq!(purchase.get(), None);
    click(&ui, 132.0, 177.0);
    assert_eq!(purchase.get(), Some(3));
    assert_eq!(card.get(), None);
}

#[test]
fn curator_banner_blocks_repeated_clicks_while_following() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_page(13);
    let shelves = Rc::new(VecModel::from(vec![HomeShelfRow {
        kind: 11,
        extent: 468,
        actions: ModelRc::new(VecModel::from(vec![SharedString::from("Подписаться")])),
        cards: ModelRc::new(VecModel::from(vec![HomeCard {
            kind: 11,
            title: "Куратор".into(),
            subtitle: "Сообщество-куратор".into(),
            ..Default::default()
        }])),
        ..Default::default()
    }]));
    ui.set_home_shelves(ModelRc::from(shelves.clone()));
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    save_snapshot(&ui, "curator-banner-preview.png");
    let clicks = Rc::new(Cell::new(0));
    let count = clicks.clone();
    ui.on_home_action(move |shelf, index| {
        assert_eq!((shelf, index), (0, 0));
        count.set(count.get() + 1);
    });
    click(&ui, 150.0, 480.0);
    assert_eq!(clicks.get(), 1);
    let mut row = shelves.row_data(0).unwrap();
    row.actions = ModelRc::new(VecModel::from(vec![SharedString::from("Секунду…")]));
    shelves.set_row_data(0, row);
    click(&ui, 150.0, 480.0);
    assert_eq!(clicks.get(), 1);
}

#[test]
fn lyrics_active_line_fills_word_by_word() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.set_lyrics_open(true);
    ui.set_lyrics_timed(true);
    ui.set_lyrics_rows(ModelRc::new(VecModel::from(vec!["hello world".into()])));
    ui.set_lyrics_active(0);
    // Общая заливка строки нулевая: картину задаёт пословная модель.
    ui.set_lyrics_fill(0.0);
    ui.set_lyrics_words(ModelRc::new(VecModel::from(vec![
        LyricWord {
            text: "hello".into(),
            fill: 1.0,
            space_after: true,
            held: false,
        },
        LyricWord {
            text: "world".into(),
            fill: 0.0,
            space_after: false,
            held: false,
        },
    ])));
    let snapshot = ui.window().take_snapshot().unwrap();
    let width = snapshot.width() as usize;
    let bytes = snapshot.as_bytes();
    let mut filled_white = false;
    let mut unfilled_max = 0u8;
    for y in 80..120 {
        for x in 20..90 {
            let pixel = (y * width + x) * 4;
            if bytes[pixel] > 240 && bytes[pixel + 1] > 240 && bytes[pixel + 2] > 240 {
                filled_white = true;
            }
        }
        for x in 100..200 {
            let pixel = (y * width + x) * 4;
            unfilled_max = unfilled_max.max(bytes[pixel]);
        }
    }
    assert!(filled_white, "первое слово должно быть залито белым");
    assert!(
        unfilled_max < 200,
        "второе слово должно оставаться приглушённым, max {unfilled_max}"
    );
    save_snapshot(&ui, "lyrics-words-preview.png");

    ui.set_lyrics_active(-1);
    ui.window().take_snapshot().unwrap();
    let model = ui.get_lyrics_words();
    let mut first = model.row_data(0).unwrap();
    first.fill = 0.5;
    model.set_row_data(0, first);
    ui.set_lyrics_active(0);
    let partial = ui.window().take_snapshot().unwrap();
    let max_intensity = |left, right| {
        (80..120)
            .flat_map(|y| (left..right).map(move |x| (y * width + x) * 4))
            .map(|offset| partial.as_bytes()[offset])
            .max()
            .unwrap()
    };
    assert!(max_intensity(20, 40) > 240);
    assert!(max_intensity(61, 78) < 200);
    save_snapshot(&ui, "lyrics-partial-word-preview.png");

    ui.set_lyrics_active(-1);
    ui.window().take_snapshot().unwrap();
    let mut first = model.row_data(0).unwrap();
    first.held = true;
    model.set_row_data(0, first);
    ui.set_lyrics_active(0);
    let held = ui.window().take_snapshot().unwrap();
    let start_of_next_word = (85..150).any(|x| {
        (80..120).any(|y| {
            let offset = (y * width + x) * 4;
            held.as_bytes()[offset] > 130
        })
    });
    assert!(start_of_next_word);
    for y in 80..120 {
        let next_word = (y * width + 85) * 4..(y * width + 150) * 4;
        assert_eq!(
            &held.as_bytes()[next_word.clone()],
            &partial.as_bytes()[next_word]
        );
    }
    assert_ne!(held.as_bytes(), partial.as_bytes());
    save_snapshot(&ui, "lyrics-held-word-preview.png");

    let lyric = Rc::new(Cell::new(None));
    let received = lyric.clone();
    ui.on_seek_lyric(move |row| received.set(Some(row)));
    click(&ui, 100.0, 104.0);
    assert_eq!(lyric.get(), Some(0));
}
#[test]
fn settings_dialog_toggles_audio_alignment() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let toggled = Rc::new(Cell::new(None));
    let flag = toggled.clone();
    ui.on_toggle_lyrics_align(move |enabled| flag.set(Some(enabled)));
    ui.set_settings_open(true);
    ui.set_lyrics_align(false);
    ui.window().take_snapshot().unwrap();
    save_snapshot(&ui, "settings-preview.png");
    click(&ui, 600.0, 329.0);
    assert_eq!(toggled.get(), Some(true));
}

#[test]
fn settings_dialog_toggles_experimental_generation() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let toggled = Rc::new(Cell::new(None));
    let flag = toggled.clone();
    ui.on_toggle_align_generate(move |enabled| flag.set(Some(enabled)));
    ui.set_settings_open(true);
    ui.set_lyrics_align(true);
    ui.set_align_generate(false);
    click(&ui, 600.0, 452.0);
    assert_eq!(toggled.get(), Some(true));
}

#[test]
fn lyrics_keep_manual_scroll_when_the_playing_line_is_outside_the_view() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    ui.set_lyrics_open(true);
    ui.set_lyrics_timed(true);
    ui.set_lyrics_rows(ModelRc::new(VecModel::from(
        (1..=40)
            .map(|line| format!("Строка {line}").into())
            .collect::<Vec<_>>(),
    )));
    ui.set_lyrics_active(0);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    let initial = ui.window().take_snapshot().unwrap();

    for _ in 0..12 {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(350.0, 270.0),
            delta_x: 0.0,
            delta_y: -120.0,
        });
    }
    slint::platform::update_timers_and_animations();
    std::thread::sleep(std::time::Duration::from_millis(550));
    slint::platform::update_timers_and_animations();
    let reading = ui.window().take_snapshot().unwrap();
    assert_ne!(reading.as_bytes(), initial.as_bytes());
    save_snapshot(&ui, "lyrics-browsing-preview.png");

    ui.set_lyrics_active(1);
    slint::platform::update_timers_and_animations();
    std::thread::sleep(std::time::Duration::from_millis(3100));
    slint::platform::update_timers_and_animations();
    let after_line_change = ui.window().take_snapshot().unwrap();
    assert_eq!(after_line_change.as_bytes(), reading.as_bytes());

    click(&ui, 1080.0, 38.0);
    slint::platform::update_timers_and_animations();
    std::thread::sleep(std::time::Duration::from_millis(550));
    slint::platform::update_timers_and_animations();
    let following = ui.window().take_snapshot().unwrap();
    assert_ne!(following.as_bytes(), reading.as_bytes());
    let lyric = Rc::new(Cell::new(None));
    let received = lyric.clone();
    ui.on_seek_lyric(move |row| received.set(Some(row)));
    click(&ui, 120.0, 104.0);
    assert_eq!(lyric.get(), Some(0));
}

#[test]
fn pause_hint_draws_dots_under_the_upcoming_row() {
    let window = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Preview(window.clone()))).unwrap();
    let ui = AppWindow::new().unwrap();
    ui.set_signed_in(true);
    window.set_size(PhysicalSize::new(1280, 800));
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(1280, 800));
    ui.set_lyrics_open(true);
    ui.set_lyrics_timed(true);
    ui.set_lyrics_rows(ModelRc::new(VecModel::from(vec!["".into(), "".into()])));
    ui.set_lyrics_pause_row(1);
    let brightness = |bytes: &[u8], width: usize, xs: std::ops::Range<usize>| -> u8 {
        xs.flat_map(|x| (168..188).map(move |y| bytes[(y * width + x) * 4]))
            .max()
            .unwrap_or(0)
    };
    // В начале паузы точки разъехались: крайние у левого и правого края.
    ui.set_lyrics_pause_fill(0.0);
    let snapshot = ui.window().take_snapshot().unwrap();
    let width = snapshot.width() as usize;
    let bytes = snapshot.as_bytes();
    let spread_left = brightness(bytes, width, 18..28);
    let spread_right = brightness(bytes, width, 54..64);
    assert!(
        spread_left > 80,
        "крайняя точка видна слева, max {spread_left}"
    );
    assert!(
        spread_right > 80,
        "крайняя точка видна справа, max {spread_right}"
    );
    // К началу строки точки съезжаются в центр.
    ui.set_lyrics_pause_fill(1.0);
    let snapshot = ui.window().take_snapshot().unwrap();
    let width = snapshot.width() as usize;
    let bytes = snapshot.as_bytes();
    let left = brightness(bytes, width, 18..34);
    let center = brightness(bytes, width, 36..46);
    assert!(left < 60, "к началу строки слева пусто, max {left}");
    assert!(center > 150, "точки съехались в центре, max {center}");
    save_snapshot(&ui, "lyrics-pause-preview.png");
}
