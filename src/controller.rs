use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::{Range, RangeInclusive};
use std::path::PathBuf;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use windows::core::{w, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    HTTP_E_STATUS_DENIED, HTTP_E_STATUS_FORBIDDEN, HTTP_E_STATUS_GONE, HTTP_E_STATUS_NOT_FOUND,
};
use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

use crate::audio::{Audio, MediaAction, Status};
use crate::queue::{Queue, Repeat};
use crate::vk::{
    Artist, AudioAttachments, CatalogCursor, CatalogPage, CatalogView, Conversation,
    HomeDestination, HomeEntry, HomeShelf, HomeShelfKind, MixOptions, Page, Playlist,
    PlaylistDraft, PlaylistPage, Profile, TimedLine, Track, Vk,
};
use crate::{
    download, generate, qr, session, AccountRow, AppWindow, ArtistRow, ConcertRowDetails, HomeCard,
    HomeShelfRow, LyricWord, MerchRowDetails, MixChoice, PlaylistRow, TrackRow,
};

type Job = Box<dyn FnOnce() + Send>;

struct Worker {
    threads: usize,
    sender: OnceCell<mpsc::Sender<Job>>,
}

impl Worker {
    fn new(threads: usize) -> Self {
        Self {
            threads,
            sender: OnceCell::new(),
        }
    }

    fn send(&self, job: Job) -> Result<(), mpsc::SendError<Job>> {
        self.sender
            .get_or_init(|| start_workers(self.threads))
            .send(job)
    }

    fn running(threads: usize) -> Self {
        Self {
            threads,
            sender: OnceCell::from(start_workers(threads)),
        }
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;

    #[test]
    fn starts_on_demand_and_finishes_queued_work_after_the_sender_is_dropped() {
        for threads in [1, ARTWORK_THREADS] {
            let worker = Worker::new(threads);
            assert!(worker.sender.get().is_none());
            let (done, finished) = mpsc::channel();
            assert!(worker
                .send(Box::new(move || done.send(42).unwrap()))
                .is_ok());
            assert!(worker.sender.get().is_some());
            drop(worker);
            assert_eq!(finished.recv_timeout(Duration::from_secs(2)).unwrap(), 42);
        }
    }
}

const ARTWORK_CACHE_BYTES: usize = 6 * 1024 * 1024;
const ARTWORK_THREADS: usize = 4;

type CoverKey = (String, u32);
type CoverUpdate = Box<dyn FnOnce(&AppWindow, slint::Image) + Send>;

struct CoverWaiter {
    generation: Arc<AtomicU64>,
    request: u64,
    update: CoverUpdate,
}

impl CoverWaiter {
    fn current(&self) -> bool {
        self.generation.load(Ordering::Relaxed) == self.request
    }
}

struct CoverRequest(Mutex<Option<Vec<CoverWaiter>>>);

impl CoverRequest {
    fn new(waiter: CoverWaiter) -> Self {
        Self(Mutex::new(Some(vec![waiter])))
    }

    fn subscribe(&self, waiter: CoverWaiter) -> Result<(), CoverWaiter> {
        let mut pending = self.0.lock().unwrap();
        let Some(waiters) = pending.as_mut() else {
            return Err(waiter);
        };
        waiters.retain(CoverWaiter::current);
        waiters.push(waiter);
        Ok(())
    }

    fn start(&self) -> bool {
        let mut pending = self.0.lock().unwrap();
        if pending
            .as_ref()
            .is_some_and(|waiters| waiters.iter().any(CoverWaiter::current))
        {
            return true;
        }
        pending.take();
        false
    }

    fn finish(&self) -> Vec<CoverWaiter> {
        self.0.lock().unwrap().take().unwrap_or_default()
    }
}

#[derive(Default)]
struct ArtworkCache {
    images: HashMap<CoverKey, slint::Image>,
    order: VecDeque<CoverKey>,
    bytes: usize,
}

#[derive(Default)]
struct HomeCoverRequests(HashMap<usize, Arc<AtomicU64>>);

impl HomeCoverRequests {
    fn retain_visible(&mut self, visible: Range<usize>) {
        self.0.retain(|index, request| {
            if visible.contains(index) {
                true
            } else {
                next_request(request);
                false
            }
        });
        for index in visible {
            self.0.entry(index).or_default();
        }
    }

    fn shelf(&self, index: usize) -> Option<&Arc<AtomicU64>> {
        self.0.get(&index)
    }
}

#[cfg(test)]
mod home_cover_request_tests {
    use super::*;

    #[test]
    fn scrolling_preserves_requests_for_shelves_still_on_screen() {
        let mut requests = HomeCoverRequests::default();
        requests.retain_visible(4..7);
        let above = requests.shelf(4).unwrap().clone();
        let visible = requests.shelf(5).unwrap().clone();
        requests.retain_visible(5..8);
        assert_eq!(above.load(Ordering::Relaxed), 1);
        assert_eq!(visible.load(Ordering::Relaxed), 0);
        assert!(Arc::ptr_eq(&visible, requests.shelf(5).unwrap()));
        assert!(requests.shelf(7).is_some());

        requests.retain_visible(4..7);
        assert!(!Arc::ptr_eq(&above, requests.shelf(4).unwrap()));
        requests.retain_visible(0..0);
        assert_eq!(visible.load(Ordering::Relaxed), 1);
    }
}

impl ArtworkCache {
    fn get(&mut self, key: &(String, u32)) -> Option<slint::Image> {
        let image = self.images.get(key).cloned()?;
        if let Some(position) = self.order.iter().position(|item| item == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
        Some(image)
    }

    fn put(&mut self, key: (String, u32), image: slint::Image) {
        let bytes = image_bytes(&image);
        // Большие баннеры (900 px) перекрывают бюджет и кэшируются редко — не держим их.
        if bytes == 0 || bytes > ARTWORK_CACHE_BYTES / 8 {
            return;
        }
        if let Some(old) = self.images.insert(key.clone(), image) {
            self.bytes = self.bytes.saturating_sub(image_bytes(&old));
            if let Some(position) = self.order.iter().position(|item| item == &key) {
                self.order.remove(position);
            }
        }
        self.order.push_back(key);
        self.bytes += bytes;
        while self.bytes > ARTWORK_CACHE_BYTES && self.order.len() > 1 {
            if let Some(old) = self.order.pop_front() {
                if let Some(image) = self.images.remove(&old) {
                    self.bytes = self.bytes.saturating_sub(image_bytes(&image));
                }
            }
        }
    }
}

fn image_bytes(image: &slint::Image) -> usize {
    let size = image.size();
    size.width as usize * size.height as usize * 3
}

thread_local! {
    static ARTWORK_CACHE: RefCell<ArtworkCache> = RefCell::new(ArtworkCache::default());
}

fn cache_get(key: &(String, u32)) -> Option<slint::Image> {
    ARTWORK_CACHE.with(|cache| cache.borrow_mut().get(key))
}

fn cache_put(key: (String, u32), image: slint::Image) {
    ARTWORK_CACHE.with(|cache| cache.borrow_mut().put(key, image));
}

#[derive(Clone, Default)]
enum Route {
    #[default]
    Library,
    Home,
    HomeSection(HomeSection, String, Box<Route>),
    Playlists {
        albums: bool,
    },
    Search(String),
    CollectionSearch(String),
    ArtistSearch(String),
    SearchLanding(Box<Route>),
    SuggestionSearch {
        query: String,
        context: Option<String>,
        previous: Box<Route>,
    },
    Artist(Artist, Box<Route>),
    ArtistTracks(Artist, Option<String>, Box<Route>),
    Playlist(Playlist, PlaylistOrigin),
    Album(Playlist, Box<Route>),
    Similar(Track, Box<Route>),
    Friends,
    Friend(Profile),
    ForYou,
    Conversations,
    Attachments(Conversation),
}

#[derive(Clone)]
enum PlaylistOrigin {
    Mine,
    Saved,
    Search(String),
    Section(Box<Route>),
    Home,
}

#[derive(Clone)]
enum HomeSection {
    Id(String),
    Url(String),
}

enum ScreenData {
    Tracks(Page<Track>),
    Playlists(PlaylistPage),
    Catalog(CatalogPage),
    Friends(Page<Profile>),
    Conversations(Page<Conversation>),
    Attachments(AudioAttachments),
}

impl Route {
    fn catalog_view(&self) -> Option<CatalogView> {
        match self {
            Self::CollectionSearch(_) => Some(CatalogView::Collections),
            Self::ArtistSearch(_) => Some(CatalogView::Artists),
            Self::Artist(..) => Some(CatalogView::ArtistPage),
            Self::ArtistTracks(..) => Some(CatalogView::ArtistTracks),
            Self::SearchLanding(_) => Some(CatalogView::SearchLanding),
            Self::Home | Self::HomeSection(..) | Self::SuggestionSearch { .. } => {
                Some(CatalogView::Home)
            }
            _ => None,
        }
    }

    fn load(
        &self,
        vk: &Vk,
        owner: i64,
        offset: usize,
        attachment: Option<&str>,
    ) -> Result<ScreenData> {
        match self {
            Self::Library => vk.library(owner, offset).map(ScreenData::Tracks),
            Self::Home => vk.home_catalog().map(ScreenData::Catalog),
            Self::HomeSection(HomeSection::Id(id), ..) => {
                vk.named_catalog_section(id).map(ScreenData::Catalog)
            }
            Self::HomeSection(HomeSection::Url(url), ..) => {
                vk.linked_catalog(url).map(ScreenData::Catalog)
            }
            Self::Playlists { albums } => vk
                .playlists(owner, offset, *albums)
                .map(ScreenData::Playlists),
            Self::Search(query) => vk.search(query, offset).map(ScreenData::Tracks),
            Self::CollectionSearch(query) => vk
                .search_catalog(query, CatalogView::Collections)
                .map(ScreenData::Catalog),
            Self::ArtistSearch(query) => vk
                .search_catalog(query, CatalogView::Artists)
                .map(ScreenData::Catalog),
            Self::SearchLanding(_) => vk.search_landing().map(ScreenData::Catalog),
            Self::SuggestionSearch { query, context, .. } => vk
                .search_suggestion(query, context.as_deref())
                .map(ScreenData::Catalog),
            Self::Artist(artist, _) => vk.artist_page(artist).map(ScreenData::Catalog),
            Self::ArtistTracks(artist, block, _) => vk
                .artist_tracks(artist, block.as_deref())
                .map(ScreenData::Catalog),
            Self::Playlist(playlist, _) | Self::Album(playlist, _) => {
                vk.playlist(playlist, offset).map(ScreenData::Tracks)
            }
            Self::Similar(track, _) => vk.similar_tracks(track, offset).map(ScreenData::Tracks),
            Self::ForYou => vk.recommendations(owner, offset).map(ScreenData::Tracks),
            Self::Friends => vk.friends(offset).map(ScreenData::Friends),
            Self::Friend(friend) => vk.library(friend.id, offset).map(ScreenData::Tracks),
            Self::Conversations => vk.conversations(offset).map(ScreenData::Conversations),
            Self::Attachments(conversation) => vk
                .audio_attachments(conversation.peer, attachment)
                .map(ScreenData::Attachments),
        }
    }
}

#[derive(Clone)]
struct QueuePage {
    route: Route,
    offset: usize,
    attachment: Option<String>,
    catalog: Option<CatalogPagination>,
}

#[derive(Clone, Default)]
struct CatalogPagination {
    pending: VecDeque<CatalogCursor>,
    seen: HashSet<CatalogCursor>,
}

impl CatalogPagination {
    fn advance(&mut self, next: Vec<CatalogCursor>) {
        self.pending.pop_front();
        for cursor in next {
            if self.seen.insert(cursor.clone()) {
                self.pending.push_back(cursor);
            }
        }
    }
}

impl QueuePage {
    fn load(
        mut self,
        mut fetch: impl FnMut(&Route, usize, Option<&str>) -> Result<ScreenData>,
    ) -> Result<(Vec<Track>, Option<Self>)> {
        for _ in 0..5 {
            match fetch(&self.route, self.offset, self.attachment.as_deref())? {
                ScreenData::Tracks(page) => {
                    self.offset += page.items.len();
                    let more = !page.items.is_empty() && (self.offset as u64) < page.count;
                    return Ok((page.items, more.then_some(self)));
                }
                ScreenData::Attachments(page) => {
                    self.attachment = page.next;
                    if !page.tracks.is_empty() || self.attachment.is_none() {
                        let more = self.attachment.is_some();
                        return Ok((page.tracks, more.then_some(self)));
                    }
                }
                _ => anyhow::bail!("Источник очереди не содержит треков"),
            }
        }
        Ok((Vec::new(), Some(self)))
    }

    fn load_artist(
        mut self,
        mut known_tracks: HashSet<(i64, i64)>,
        mut fetch: impl FnMut(&CatalogCursor) -> Result<CatalogPage>,
        mut can_play: impl FnMut(&Track) -> bool,
    ) -> Result<(Vec<Track>, Option<Self>)> {
        let Some(catalog) = &mut self.catalog else {
            return Ok((Vec::new(), None));
        };
        let mut tracks = Vec::new();
        // Catalog responses may contain only metadata or tracks already in the queue.
        for _ in 0..25 {
            let Some(cursor) = catalog.pending.front() else {
                break;
            };
            let page = fetch(cursor)?;
            catalog.advance(page.next);
            let batch: Vec<_> = page
                .tracks
                .into_iter()
                .filter(|track| known_tracks.insert((track.owner_id, track.id)))
                .collect();
            let ready = batch.iter().any(&mut can_play);
            tracks.extend(batch);
            if ready {
                break;
            }
        }
        let more = !catalog.pending.is_empty();
        Ok((tracks, more.then_some(self)))
    }
}

#[cfg(test)]
mod queue_page_tests {
    use super::{
        shelf_card_limit, Artist, AudioAttachments, CatalogCursor, CatalogPage, CatalogPagination,
        HomeShelfKind, Page, QueuePage, Route, ScreenData, Track,
    };
    use std::collections::{HashSet, VecDeque};

    #[test]
    fn artist_track_shelves_do_not_cap_the_vk_response() {
        let artist = Route::Artist(
            Artist::from_id("artist".into(), "Артист".into()),
            Box::new(Route::Home),
        );
        for kind in [HomeShelfKind::Tracks, HomeShelfKind::TracksFull] {
            assert_eq!((0..24).take(shelf_card_limit(&artist, kind)).count(), 24);
        }
    }

    #[test]
    fn reads_at_the_saved_offset_and_exhausts_the_source() {
        let page = QueuePage {
            route: Route::Search("fixture".into()),
            offset: 100,
            attachment: None,
            catalog: None,
        };
        let (rows, next) = page
            .load(|route, offset, cursor| {
                assert!(matches!(route, Route::Search(query) if query == "fixture"));
                assert_eq!((offset, cursor), (100, None));
                Ok(ScreenData::Tracks(Page {
                    items: vec![Track::default()],
                    count: 102,
                }))
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        let (_, next) = next
            .unwrap()
            .load(|_, offset, _| {
                assert_eq!(offset, 101);
                Ok(ScreenData::Tracks(Page {
                    items: vec![Track::default()],
                    count: 102,
                }))
            })
            .unwrap();
        assert!(next.is_none());
    }

    #[test]
    fn artist_queue_skips_duplicates_and_catalog_pages_without_tracks() {
        let cursor = |start: usize| CatalogCursor {
            section: "artist".into(),
            start: start.to_string(),
        };
        let first = cursor(0);
        let page = QueuePage {
            route: Route::Library,
            offset: 0,
            attachment: None,
            catalog: Some(CatalogPagination {
                pending: VecDeque::from([first.clone()]),
                seen: HashSet::from([first]),
            }),
        };
        let track = |id| Track {
            id,
            owner_id: 10,
            ..Track::default()
        };
        let (rows, next) = page
            .load_artist(
                HashSet::from([(10, 1)]),
                |current| {
                    let index = current.start.parse::<usize>().unwrap();
                    let tracks = match index {
                        0..=5 => vec![track(1)],
                        6 => vec![],
                        7 => vec![track(2)],
                        8 => vec![track(2), track(3), track(3)],
                        _ => panic!("unexpected cursor"),
                    };
                    Ok(CatalogPage {
                        rows: vec![],
                        artists: vec![],
                        tracks,
                        next: vec![cursor(0), cursor(index + 1)],
                        shelves: vec![],
                        home_entries: vec![],
                    })
                },
                |track| track.id == 3,
            )
            .unwrap();
        assert_eq!(
            rows.iter().map(|track| track.id).collect::<Vec<_>>(),
            [2, 3]
        );
        let next = next.unwrap().catalog.unwrap();
        assert!(next.pending == VecDeque::from([cursor(9)]));
    }

    #[test]
    fn skips_a_page_of_attachments_without_audio() {
        let page = QueuePage {
            route: Route::Library,
            offset: 0,
            attachment: Some("first".into()),
            catalog: None,
        };
        let (rows, next) = page
            .load(|_, _, cursor| match cursor {
                Some("first") => Ok(ScreenData::Attachments(AudioAttachments {
                    tracks: vec![],
                    next: Some("second".into()),
                })),
                Some("second") => Ok(ScreenData::Attachments(AudioAttachments {
                    tracks: vec![Track::default()],
                    next: None,
                })),
                _ => panic!("unexpected cursor {cursor:?}"),
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(next.is_none());
    }
}

#[cfg(test)]
mod artwork_cache_tests {
    use super::{ArtworkCache, ARTWORK_CACHE_BYTES};

    fn image(width: u32, height: u32) -> slint::Image {
        slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(
            width, height,
        ))
    }

    #[test]
    fn artwork_cache_hits_and_evicts_the_oldest_entries() {
        let mut cache = ArtworkCache::default();
        let first = ("https://example.com/first.jpg".to_owned(), 68);
        let second = ("https://example.com/second.jpg".to_owned(), 68);
        cache.put(first.clone(), image(68, 68));
        cache.put(second.clone(), image(68, 68));
        assert!(cache.get(&first).is_some());
        // Повторное чтение делает запись недавней, поэтому вытесняется вторая.
        cache.get(&first);
        let count = ARTWORK_CACHE_BYTES / (400 * 400 * 3) + 2;
        for index in 0..count {
            let key = (format!("https://example.com/{index}.jpg"), 400);
            cache.put(key, image(400, 400));
        }
        assert!(cache.bytes <= ARTWORK_CACHE_BYTES);
        assert!(cache.get(&first).is_none());
    }

    #[test]
    fn oversized_artwork_is_not_cached() {
        let mut cache = ArtworkCache::default();
        let key = ("https://example.com/banner.jpg".to_owned(), 900);
        cache.put(key.clone(), image(900, 900));
        assert!(cache.get(&key).is_none());
        assert_eq!(cache.bytes, 0);
    }
}

#[cfg(test)]
mod cover_request_tests {
    use super::*;

    #[test]
    fn one_cover_request_keeps_the_current_recipients_and_reopens_after_cancellation() {
        let old = Arc::new(AtomicU64::new(0));
        let current = Arc::new(AtomicU64::new(0));
        let waiter = |generation: &Arc<AtomicU64>| CoverWaiter {
            generation: generation.clone(),
            request: generation.load(Ordering::Relaxed),
            update: Box::new(|_, _| {}),
        };
        let pending = CoverRequest::new(waiter(&old));
        assert!(pending.subscribe(waiter(&current)).is_ok());
        next_request(&old);
        assert!(pending.start());
        assert_eq!(
            pending
                .finish()
                .into_iter()
                .filter(CoverWaiter::current)
                .count(),
            1
        );

        let obsolete = CoverRequest::new(waiter(&old));
        next_request(&old);
        assert!(!obsolete.start());
        assert!(obsolete.subscribe(waiter(&current)).is_err());
    }
}

struct PlaylistPicker {
    audio_ids: Vec<String>,
    rows: Vec<Playlist>,
    offset: usize,
    refresh_on_close: Option<(i64, i64)>,
}

enum LibraryEdit {
    Add(Track),
    Restore(i64),
    Remove(i64),
}

impl LibraryEdit {
    fn for_track(track: Track, saved: Option<i64>, account: i64, toggle: bool) -> Option<Self> {
        match saved {
            Some(id) if toggle => Some(Self::Remove(id)),
            Some(_) => None,
            None if track.owner_id == account => Some(Self::Restore(track.id)),
            None => Some(Self::Add(track)),
        }
    }

    fn apply(self, vk: &Vk, account: i64) -> Result<(i64, bool)> {
        match self {
            Self::Add(track) => Ok((vk.add_track(&track)?, true)),
            Self::Restore(id) => {
                vk.restore_library_track(account, id)?;
                Ok((id, true))
            }
            Self::Remove(id) => {
                vk.delete_library_track(account, id)?;
                Ok((id, false))
            }
        }
    }
}

fn library_edits(
    tracks: Vec<Track>,
    marks: &session::LibraryMarks,
    account: i64,
    toggle: bool,
) -> (Vec<((i64, i64), LibraryEdit)>, usize) {
    let mut seen = HashSet::new();
    let mut edits = Vec::new();
    let mut already = 0;
    for track in tracks {
        let source = (track.owner_id, track.id);
        if !seen.insert(source) {
            continue;
        }
        let saved = marks.saved_id(account, source);
        if let Some(edit) = LibraryEdit::for_track(track, saved, account, toggle) {
            edits.push((source, edit));
        } else {
            already += 1;
        }
    }
    (edits, already)
}

#[cfg(test)]
#[test]
fn adding_a_library_selection_skips_saved_copies_and_restores_deleted_own_tracks() {
    let account = 5;
    let mut marks = session::LibraryMarks::default();
    marks.mark_saved(account, (9, 7), 50);
    marks.mark_deleted(11);
    let track = |owner_id, id| Track {
        owner_id,
        id,
        ..Track::default()
    };
    let (edits, already) = library_edits(
        vec![
            track(5, 10),
            track(5, 11),
            track(9, 7),
            track(9, 8),
            track(9, 8),
        ],
        &marks,
        account,
        false,
    );
    assert_eq!(already, 2);
    assert_eq!(edits.len(), 2);
    assert!(matches!(edits[0], ((5, 11), LibraryEdit::Restore(11))));
    assert!(matches!(edits[1], ((9, 8), LibraryEdit::Add(_))));
}

#[derive(Default)]
struct TrackSelection {
    rows: BTreeSet<usize>,
    anchor: Option<usize>,
}

impl TrackSelection {
    fn tracks<'a>(&'a self, tracks: &'a [Track]) -> impl Iterator<Item = &'a Track> + 'a {
        self.rows.iter().filter_map(move |&index| tracks.get(index))
    }

    fn audio_ids(&self, tracks: &[Track]) -> Vec<String> {
        let mut seen = HashSet::new();
        self.tracks(tracks)
            .map(Track::full_id)
            .filter(|id| seen.insert(id.clone()))
            .collect()
    }

    fn toggle(&mut self, row: usize, extend: bool) -> (RangeInclusive<usize>, bool) {
        let start = self.anchor.filter(|_| extend).unwrap_or(row);
        let range = start.min(row)..=start.max(row);
        let select = !self.rows.contains(&row);
        if select {
            self.rows.extend(range.clone());
        } else {
            for row in range.clone() {
                self.rows.remove(&row);
            }
        }
        self.anchor = Some(row);
        (range, select)
    }
}

#[cfg(test)]
#[test]
fn shift_toggles_the_range_from_the_last_selected_row() {
    let mut selection = TrackSelection::default();
    assert_eq!(selection.toggle(1, true), (1..=1, true));
    assert_eq!(selection.toggle(4, true), (1..=4, true));
    assert_eq!(
        selection.rows.iter().copied().collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(selection.toggle(2, true), (2..=4, false));
    assert_eq!(selection.rows.iter().copied().collect::<Vec<_>>(), vec![1]);
    assert_eq!(selection.toggle(6, false), (6..=6, true));
    assert_eq!(
        selection.rows.iter().copied().collect::<Vec<_>>(),
        vec![1, 6]
    );
}

#[cfg(test)]
#[test]
fn playlist_picker_preserves_selected_order_and_deduplicates_audio_ids() {
    let track = |owner_id, id| Track {
        owner_id,
        id,
        ..Track::default()
    };
    let tracks = [track(5, 7), track(5, 8), track(5, 7), track(6, 7)];
    let selection = TrackSelection {
        rows: BTreeSet::from([3, 2, 0, 20]),
        anchor: None,
    };
    assert_eq!(selection.audio_ids(&tracks), vec!["5_7", "6_7"]);
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum QueueSource {
    #[default]
    Other,
    Library,
    Playlist(i64, i64),
}

#[derive(Default)]
struct QueueFailures {
    unavailable: HashSet<(i64, i64)>,
    consecutive: u8,
}

struct WaveContinuation {
    own_music: bool,
    options: MixOptions,
    loading: bool,
    waiting: bool,
    retries: usize,
}

// From mferror.h. Windows Media can report these in place of HTTP status HRESULTs.
const MF_E_NET_SERVER_ACCESSDENIED: HRESULT = HRESULT(0xC00D4285_u32 as i32);
const MF_E_NET_RESOURCE_GONE: HRESULT = HRESULT(0xC00D428B_u32 as i32);

#[derive(Default)]
struct StreamAttempt {
    refreshed: bool,
    started: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum StreamRecovery {
    Refresh,
    Skip,
    Report,
}

impl StreamAttempt {
    fn on_failure(&self, failure: Option<u32>) -> StreamRecovery {
        if self.started {
            return StreamRecovery::Report;
        }
        let Some(failure) = failure.map(|code| HRESULT(code as i32)) else {
            return StreamRecovery::Report;
        };
        let missing = matches!(
            failure,
            HTTP_E_STATUS_NOT_FOUND | HTTP_E_STATUS_GONE | MF_E_NET_RESOURCE_GONE
        );
        let denied = matches!(
            failure,
            HTTP_E_STATUS_DENIED | HTTP_E_STATUS_FORBIDDEN | MF_E_NET_SERVER_ACCESSDENIED
        );
        match (missing, denied, self.refreshed) {
            (true, _, false) | (_, true, false) => StreamRecovery::Refresh,
            (true, _, true) => StreamRecovery::Skip,
            _ => StreamRecovery::Report,
        }
    }
}

#[cfg(test)]
#[test]
fn stale_streams_refresh_once_and_only_missing_tracks_can_be_skipped_afterward() {
    let code = |value: windows::core::HRESULT| Some(value.0 as u32);
    let first = StreamAttempt::default();
    for status in [
        HTTP_E_STATUS_DENIED,
        HTTP_E_STATUS_FORBIDDEN,
        HTTP_E_STATUS_NOT_FOUND,
        HTTP_E_STATUS_GONE,
        MF_E_NET_RESOURCE_GONE,
        MF_E_NET_SERVER_ACCESSDENIED,
    ] {
        assert_eq!(first.on_failure(code(status)), StreamRecovery::Refresh);
    }
    assert_eq!(first.on_failure(None), StreamRecovery::Report);
    assert_eq!(
        first.on_failure(code(windows::Win32::Foundation::HTTP_E_STATUS_SERVER_ERROR)),
        StreamRecovery::Report
    );
    let retried = StreamAttempt {
        refreshed: true,
        started: false,
    };
    assert_eq!(
        retried.on_failure(code(HTTP_E_STATUS_NOT_FOUND)),
        StreamRecovery::Skip
    );
    assert_eq!(
        retried.on_failure(code(HTTP_E_STATUS_GONE)),
        StreamRecovery::Skip
    );
    assert_eq!(
        retried.on_failure(code(HTTP_E_STATUS_FORBIDDEN)),
        StreamRecovery::Report
    );
    assert_eq!(
        retried.on_failure(code(MF_E_NET_RESOURCE_GONE)),
        StreamRecovery::Skip
    );
    assert_eq!(
        retried.on_failure(code(MF_E_NET_SERVER_ACCESSDENIED)),
        StreamRecovery::Report
    );
    let playing = StreamAttempt {
        refreshed: false,
        started: true,
    };
    assert_eq!(
        playing.on_failure(code(HTTP_E_STATUS_NOT_FOUND)),
        StreamRecovery::Report
    );
}

impl QueueFailures {
    fn allows(&self, track: &Track) -> bool {
        !self.unavailable.contains(&(track.owner_id, track.id))
    }

    fn skip(&mut self, key: (i64, i64)) -> bool {
        self.unavailable.insert(key);
        self.consecutive = self.consecutive.saturating_add(1);
        self.consecutive <= 5
    }
}

#[cfg(test)]
#[test]
fn unavailable_tracks_are_skipped_and_retries_are_bounded() {
    let mut failures = QueueFailures::default();
    let track = Track {
        owner_id: 7,
        id: 2,
        ..Track::default()
    };
    assert!(failures.allows(&track));
    assert!(failures.skip((7, 2)));
    assert!(!failures.allows(&track));
    let mut queue = Queue::default();
    queue.replace(
        vec![
            track,
            Track {
                owner_id: 7,
                id: 8,
                ..Track::default()
            },
        ],
        0,
    );
    queue.set_mode(Repeat::One);
    assert_eq!(
        queue.next_matching(true, true, |track| failures.allows(track)),
        Some(1)
    );
    for id in 3..=6 {
        assert!(failures.skip((7, id)));
    }
    assert!(!failures.skip((7, 7)));
}

impl QueueSource {
    fn from_route(route: &Route) -> Self {
        match route {
            Route::Library => Self::Library,
            Route::Playlist(playlist, _) => Self::Playlist(playlist.owner_id, playlist.id),
            _ => Self::Other,
        }
    }
}

enum RemovalTarget {
    Library(i64),
    Playlist(Playlist),
}

impl RemovalTarget {
    fn from_route(route: &Route, account: i64) -> Option<Self> {
        match route {
            Route::Library => Some(Self::Library(account)),
            Route::Playlist(playlist, _) if playlist.editable_by(account) => {
                Some(Self::Playlist(playlist.clone()))
            }
            _ => None,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Library(_) => "Моя музыка",
            Self::Playlist(playlist) => &playlist.title,
        }
    }

    fn allows(&self, track: &Track) -> bool {
        match self {
            Self::Library(owner) => track.owner_id == *owner,
            Self::Playlist(_) => true,
        }
    }

    fn remove(&self, vk: &Vk, track: &Track) -> Result<()> {
        match self {
            Self::Library(owner) => vk.delete_library_track(*owner, track.id),
            Self::Playlist(playlist) => vk.remove_from_playlist(playlist, track),
        }
    }

    fn queue_source(&self) -> QueueSource {
        match self {
            Self::Library(_) => QueueSource::Library,
            Self::Playlist(playlist) => QueueSource::Playlist(playlist.owner_id, playlist.id),
        }
    }

    fn editor_mode(&self) -> i32 {
        match self {
            Self::Library(_) => 8,
            Self::Playlist(_) => 6,
        }
    }
}

#[cfg(test)]
#[test]
fn bulk_library_removal_targets_only_the_current_accounts_copies() {
    let target = RemovalTarget::from_route(&Route::Library, 5).unwrap();
    assert!(target.allows(&Track {
        owner_id: 5,
        id: 7,
        ..Track::default()
    }));
    assert!(!target.allows(&Track {
        owner_id: 9,
        id: 7,
        ..Track::default()
    }));
    assert!(target.queue_source() == QueueSource::Library);
    assert!(RemovalTarget::from_route(&Route::Search("трек".into()), 5).is_none());
}

#[derive(Default)]
struct State {
    session: Option<(Vk, Profile)>,
    download_folder: Option<PathBuf>,
    skipped_performers: HashSet<String>,
    disliked_tracks: HashMap<(i64, i64), bool>,
    pending_dislikes: HashMap<(i64, i64), uuid::Uuid>,
    route: Route,
    tracks: Vec<Track>,
    track_selection: TrackSelection,
    playlists: Vec<Playlist>,
    artists: Vec<Artist>,
    friends: Vec<Profile>,
    conversations: Vec<Conversation>,
    next_offset: usize,
    next_attachment: Option<String>,
    catalog: CatalogPagination,
    visible_covers: Range<usize>,
    home_cover_requests: HomeCoverRequests,
    pending_delete: Vec<Track>,
    track_artists: Vec<Artist>,
    picker: Option<PlaylistPicker>,
    library_marks: session::LibraryMarks,
    queue: Queue,
    queue_source: QueueSource,
    queue_failures: QueueFailures,
    stream_attempt: StreamAttempt,
    queue_page: Option<QueuePage>,
    wave: Option<WaveContinuation>,
    queue_loading: bool,
    home_seen: HashSet<(String, i32, i32)>,
    home_entries: Vec<HomeEntry>,
    curator_updates: HashSet<(i64, String)>,
    product_updates: HashSet<(i64, i64, i64)>,
    wave_options: MixOptions,
    wave_choices: Vec<(String, String)>,
    current: Option<Track>,
    broadcast: bool,
    lyrics: Vec<TimedLine>,
    align_lyrics: bool,
    align_generate: bool,
    downloading: bool,
    audio: Audio,
    /// Последняя сглаженная позиция и момент её расчёта: Windows отдаёт
    /// позицию рывками, поэтому между замерами время идёт само.
    position_sync: PositionClock,
}

impl State {
    fn smoothed_position(&mut self) -> Duration {
        let (observed, advancing) = self.audio.position_sample();
        if !self.stream_attempt.started && !observed.is_zero() {
            self.stream_attempt.started = true;
            self.queue_failures.consecutive = 0;
        }
        self.position_sync
            .update(observed, advancing, Instant::now())
    }
}

#[derive(Default)]
struct PositionClock {
    sample: Option<(Duration, Instant)>,
    shown: Duration,
    seeking: Option<(Duration, Duration, Instant)>,
}

impl PositionClock {
    fn seek(&mut self, target: Duration, now: Instant) {
        let previous = self.sample.map_or(self.shown, |(position, _)| position);
        let tolerance = (previous.abs_diff(target) / 2).min(Duration::from_millis(250));
        self.sample = None;
        self.shown = target;
        self.seeking = Some((target, tolerance, now));
    }

    fn update(&mut self, observed: Duration, advancing: bool, now: Instant) -> Duration {
        const MAX_PREDICTION: Duration = Duration::from_millis(250);
        if let Some((target, tolerance, since)) = self.seeking {
            if observed.abs_diff(target) > tolerance
                && now.saturating_duration_since(since) < Duration::from_millis(500)
            {
                return self.shown;
            }
            self.seeking = None;
            self.shown = observed;
        }
        if !advancing {
            self.sample = None;
            self.shown = self.shown.max(observed);
            return self.shown;
        }
        if self.sample.is_none_or(|(previous, _)| previous != observed) {
            self.sample = Some((observed, now));
        }
        if let Some((position, since)) = self.sample {
            let elapsed = now.saturating_duration_since(since).min(MAX_PREDICTION);
            self.shown = self.shown.max(position.saturating_add(elapsed));
        }
        self.shown
    }
}

#[cfg(test)]
mod position_clock_tests {
    use super::{Duration, Instant, PositionClock};

    #[test]
    fn stale_samples_do_not_rewind_or_run_unbounded() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let mut clock = PositionClock::default();
        assert_eq!(clock.update(ms(1000), true, now), ms(1000));
        assert_eq!(clock.update(ms(1000), true, now + ms(160)), ms(1160));
        assert_eq!(clock.update(ms(1000), true, now + ms(210)), ms(1210));
        assert_eq!(clock.update(ms(1000), true, now + ms(900)), ms(1250));
        assert_eq!(clock.update(ms(1130), true, now + ms(1000)), ms(1250));
        assert_eq!(clock.update(ms(1130), false, now + ms(1150)), ms(1250));
        assert_eq!(clock.update(ms(1130), false, now + ms(3000)), ms(1250));
    }

    #[test]
    fn backward_seek_ignores_the_position_from_before_the_seek() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let mut clock = PositionClock::default();
        assert_eq!(clock.update(ms(4000), true, now), ms(4000));
        clock.seek(ms(900), now + ms(40));
        assert_eq!(clock.update(ms(4000), true, now + ms(80)), ms(900));
        assert_eq!(clock.update(ms(900), true, now + ms(120)), ms(900));
        assert_eq!(clock.update(ms(900), true, now + ms(160)), ms(940));
        clock.seek(ms(750), now + ms(200));
        assert_eq!(clock.update(ms(900), true, now + ms(240)), ms(750));
        assert_eq!(clock.update(ms(750), true, now + ms(280)), ms(750));
    }
}

const DOWNLOAD_QUEUE_LIMIT: usize = 32;
const DOWNLOAD_HISTORY_LIMIT: usize = 12;

struct DownloadJob {
    source: download::Source,
    folder: PathBuf,
}

struct ActiveDownload {
    control: Arc<download::Control>,
    can_pause: bool,
    visible: bool,
}

#[derive(Default)]
struct Downloads {
    pending: VecDeque<DownloadJob>,
    current: Option<ActiveDownload>,
    history: VecDeque<SharedString>,
}

impl Downloads {
    fn take_next(&mut self) -> Option<DownloadJob> {
        if self.current.is_some() {
            return None;
        }
        let job = self.pending.pop_front()?;
        self.current = Some(ActiveDownload {
            control: Arc::default(),
            can_pause: job.source.can_pause(),
            visible: true,
        });
        Some(job)
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.history.clear();
        if let Some(current) = &mut self.current {
            current.visible = false;
            current.control.cancel();
        }
    }
}

#[cfg(test)]
mod download_queue_tests {
    use super::*;

    #[test]
    fn only_one_job_runs_and_logout_discards_pending_jobs() {
        let job = |title: &str| DownloadJob {
            folder: PathBuf::new(),
            source: download::Source::Track(Track {
                title: title.into(),
                ..Track::default()
            }),
        };
        let mut queue = Downloads::default();
        queue
            .pending
            .extend([job("First"), job("Remove"), job("Next")]);
        assert_eq!(queue.take_next().unwrap().source.title(), "First");
        assert!(queue.take_next().is_none());
        assert_eq!(queue.pending.remove(0).unwrap().source.title(), "Remove");
        queue.current.take();
        assert_eq!(queue.take_next().unwrap().source.title(), "Next");

        queue.pending.push_back(job("Previous account"));
        queue.reset();
        let current = queue.current.as_ref().unwrap();
        assert!(!current.visible);
        assert!(current.control.is_cancelled());
        assert!(queue.pending.is_empty());
        queue.pending.push_back(job("New account"));
        assert!(queue.take_next().is_none());
        queue.current.take();
        assert_eq!(queue.take_next().unwrap().source.title(), "New account");
    }
}

struct Controller {
    ui: slint::Weak<AppWindow>,
    state: RefCell<State>,
    request: Arc<AtomicU64>,
    audio_request: Arc<AtomicU64>,
    media_controls: Arc<AtomicU64>,
    lyrics_request: Arc<AtomicU64>,
    queue_request: Arc<AtomicU64>,
    library_edit_request: Arc<AtomicU64>,
    wave_request: Arc<AtomicU64>,
    wave_tail_request: Arc<AtomicU64>,
    wave_settings_request: Arc<AtomicU64>,
    artwork_request: Arc<AtomicU64>,
    grid_request: Arc<AtomicU64>,
    pending_home_viewport: Cell<Option<Range<usize>>>,
    picker_request: Arc<AtomicU64>,
    broadcast_request: Arc<AtomicU64>,
    network: Worker,
    media: Worker,
    wave_network: Worker,
    artwork: Worker,
    cover_requests: RefCell<HashMap<CoverKey, Arc<CoverRequest>>>,
    align: Worker,
    qr_codes: RefCell<Option<mpsc::Sender<String>>>,
    downloads: RefCell<Downloads>,
    generation: RefCell<Option<Arc<generate::Generation>>>,
    timer: Timer,
    weak_self: RcWeak<Controller>,
}

pub fn connect(ui: &AppWindow) {
    let app = Rc::new_cyclic(|weak| Controller {
        ui: ui.as_weak(),
        state: RefCell::new(State {
            download_folder: session::restore_download_folder(),
            skipped_performers: session::restore_skipped_performers(),
            ..State::default()
        }),
        request: Arc::new(AtomicU64::new(0)),
        audio_request: Arc::new(AtomicU64::new(0)),
        media_controls: Arc::new(AtomicU64::new(0)),
        lyrics_request: Arc::new(AtomicU64::new(0)),
        queue_request: Arc::new(AtomicU64::new(0)),
        library_edit_request: Arc::new(AtomicU64::new(0)),
        wave_request: Arc::new(AtomicU64::new(0)),
        wave_tail_request: Arc::new(AtomicU64::new(0)),
        wave_settings_request: Arc::new(AtomicU64::new(0)),
        artwork_request: Arc::new(AtomicU64::new(0)),
        grid_request: Arc::new(AtomicU64::new(0)),
        pending_home_viewport: Cell::default(),
        picker_request: Arc::new(AtomicU64::new(0)),
        broadcast_request: Arc::new(AtomicU64::new(0)),
        network: worker(),
        media: Worker::running(1),
        wave_network: worker(),
        artwork: Worker::new(ARTWORK_THREADS),
        cover_requests: RefCell::default(),
        align: worker(),
        qr_codes: RefCell::new(None),
        downloads: RefCell::default(),
        generation: RefCell::default(),
        timer: Timer::default(),
        weak_self: weak.clone(),
    });
    ui.set_has_download_folder(app.state.borrow().download_folder.is_some());
    if let Some(saved) = session::restore_playback_mode() {
        if let Some(mode) = Repeat::from_setting(&saved) {
            app.state.borrow_mut().queue.set_mode(mode);
        }
    }
    ui.set_repeat_mode(repeat_mode_ui(app.state.borrow().queue.mode()));
    ui.set_lyrics_source(session::restore_lyrics_source().unwrap_or(0));
    let align_lyrics = session::restore_align_lyrics();
    app.state.borrow_mut().align_lyrics = align_lyrics;
    ui.set_lyrics_align(align_lyrics);
    let align_generate = session::restore_align_generate();
    app.state.borrow_mut().align_generate = align_generate;
    ui.set_align_generate(align_generate);
    ACTIVE.with(|active| active.replace(Rc::downgrade(&app)));
    ui.on_token_login({
        let app = app.clone();
        move |value| {
            let token = value.trim().to_owned();
            if !token.is_empty() {
                app.login(move || Ok(session::SavedSession::new(token, None)), false);
            }
        }
    });
    ui.on_import_login({
        let app = app.clone();
        move || {
            app.login(
                || session::import_legacy().map(|token| session::SavedSession::new(token, None)),
                true,
            )
        }
    });
    ui.on_qr_login({
        let app = app.clone();
        move || app.start_qr()
    });
    ui.on_qr_submit({
        let app = app.clone();
        move |value| {
            let value = value.trim();
            if value.len() == 6 && value.bytes().all(|digit| digit.is_ascii_digit()) {
                if let Some(sender) = app.qr_codes.borrow().as_ref() {
                    let _ = sender.send(value.to_owned());
                }
            } else if let Some(ui) = app.ui.upgrade() {
                ui.set_qr_status("Введите шестизначный код из VK".into());
            }
        }
    });
    ui.on_qr_back({
        let app = app.clone();
        move || {
            next_request(&app.request);
            app.qr_codes.borrow_mut().take();
            if let Some(ui) = app.ui.upgrade() {
                ui.set_qr_open(false);
                ui.set_busy(false);
            }
        }
    });
    ui.on_logout({
        let app = app.clone();
        move || app.logout()
    });
    ui.on_open_accounts({
        let app = app.clone();
        move || {
            if let Some(ui) = app.ui.upgrade() {
                ui.set_accounts_message(SharedString::default());
                app.update_accounts(&ui);
                ui.set_settings_open(false);
                ui.set_accounts_open(true);
            }
        }
    });
    ui.on_switch_account({
        let app = app.clone();
        move |id| {
            if let Ok(id) = id.parse::<i64>() {
                app.login(move || session::restore_account(id), false);
            }
        }
    });
    ui.on_add_account({
        let app = app.clone();
        move || {
            app.reset_session();
            if let Some(ui) = app.ui.upgrade() {
                ui.set_accounts_open(false);
                ui.set_message(SharedString::default());
            }
        }
    });
    ui.on_forget_account({
        let app = app.clone();
        move |id| {
            let Ok(id) = id.parse::<i64>() else { return };
            let Some(ui) = app.ui.upgrade() else { return };
            if app.current_account() != Some(id) {
                match session::forget_account(id) {
                    Ok(()) => {
                        ui.set_accounts_message(SharedString::default());
                        app.update_accounts(&ui);
                    }
                    Err(_) => ui.set_accounts_message(
                        "Не удалось удалить аккаунт с этого компьютера".into(),
                    ),
                }
            }
        }
    });
    ui.on_navigate({
        let app = app.clone();
        move |page| {
            if page == 16 {
                app.open_search_landing();
                return;
            }
            app.open(match page {
                0 => Route::Library,
                1 => Route::Playlists { albums: false },
                4 => Route::Playlists { albums: true },
                5 => Route::Friends,
                6 => Route::Conversations,
                7 => Route::ForYou,
                14 => Route::Home,
                _ => return,
            });
        }
    });
    ui.on_search({
        let app = app.clone();
        move |query, category| {
            let query = query.trim().to_owned();
            if !query.is_empty() {
                app.open(match category {
                    1 => Route::CollectionSearch(query),
                    2 => Route::ArtistSearch(query),
                    _ => Route::Search(query),
                });
            } else {
                app.open_search_landing();
            }
        }
    });
    ui.on_open_playlist({
        let app = app.clone();
        move |index| {
            let route = {
                let state = app.state.borrow();
                let origin = match &state.route {
                    Route::CollectionSearch(query) => PlaylistOrigin::Search(query.clone()),
                    Route::Artist(..)
                    | Route::HomeSection(..)
                    | Route::SearchLanding(_)
                    | Route::SuggestionSearch { .. } => {
                        PlaylistOrigin::Section(Box::new(state.route.clone()))
                    }
                    Route::Home => PlaylistOrigin::Home,
                    Route::Playlists { albums: true } => PlaylistOrigin::Saved,
                    Route::Playlists { albums: false } => PlaylistOrigin::Mine,
                    _ => return,
                };
                state
                    .playlists
                    .get(index as usize)
                    .cloned()
                    .map(|playlist| Route::Playlist(playlist, origin))
            };
            if let Some(route) = route {
                let cover = app
                    .ui
                    .upgrade()
                    .and_then(|ui| ui.get_playlists().row_data(index as usize))
                    .map(|row| row.cover)
                    .unwrap_or_default();
                app.open_collection(route, cover);
            }
        }
    });
    ui.on_go_back({
        let app = app.clone();
        move || {
            let route = match &app.state.borrow().route {
                Route::Playlist(_, PlaylistOrigin::Mine) => Route::Playlists { albums: false },
                Route::Playlist(_, PlaylistOrigin::Saved) => Route::Playlists { albums: true },
                Route::Playlist(_, PlaylistOrigin::Search(query)) => {
                    Route::CollectionSearch(query.clone())
                }
                Route::Playlist(_, PlaylistOrigin::Home) => Route::Home,
                Route::Playlist(_, PlaylistOrigin::Section(previous))
                | Route::HomeSection(_, _, previous)
                | Route::SearchLanding(previous)
                | Route::SuggestionSearch { previous, .. }
                | Route::Artist(_, previous)
                | Route::ArtistTracks(_, _, previous)
                | Route::Album(_, previous)
                | Route::Similar(_, previous) => (**previous).clone(),
                Route::Friend(_) => Route::Friends,
                Route::Attachments(_) => Route::Conversations,
                _ => return,
            };
            if matches!(
                route,
                Route::Playlist(..) | Route::Album(..) | Route::Similar(..) | Route::Artist(..)
            ) {
                app.open_collection(route, slint::Image::default());
            } else {
                app.open(route);
            }
        }
    });
    ui.on_open_artist({
        let app = app.clone();
        move |index| {
            let route = {
                let state = app.state.borrow();
                state
                    .artists
                    .get(index as usize)
                    .cloned()
                    .map(|artist| Route::Artist(artist, Box::new(state.route.clone())))
            };
            if let Some(route) = route {
                app.open_collection(route, slint::Image::default());
            }
        }
    });
    ui.on_open_artist_tracks({
        let app = app.clone();
        move || {
            let route = {
                let state = app.state.borrow();
                let Route::Artist(artist, _) = &state.route else {
                    return;
                };
                let block = state
                    .home_entries
                    .iter()
                    .filter(|entry| {
                        entry.kind == HomeShelfKind::ArtistBanner && entry.id == artist.id
                    })
                    .flat_map(|entry| &entry.buttons)
                    .filter_map(|button| {
                        let id = button.block_id.as_deref().filter(|id| !id.is_empty())?;
                        let kind = button.action.as_ref()?.kind.as_deref()?;
                        let rank = match kind {
                            "play_audios_from_block" => 0,
                            "play_shuffled_audios_from_block" => 1,
                            _ => return None,
                        };
                        Some((rank, id))
                    })
                    .min_by_key(|(rank, _)| *rank)
                    .map(|(_, id)| id.to_owned());
                Route::ArtistTracks(artist.clone(), block, Box::new(state.route.clone()))
            };
            app.open(route);
        }
    });
    ui.on_start_wave({
        let app = app.clone();
        move |own_music| app.start_wave(own_music)
    });
    ui.on_wave_settings({
        let app = app.clone();
        move || app.open_wave_settings()
    });
    ui.on_wave_setting_changed({
        let window = ui.as_weak();
        move |index, selected| {
            if let Some(ui) = window.upgrade() {
                let model = ui.get_wave_choices();
                if let Some(mut row) = model.row_data(index as usize) {
                    row.selected = selected;
                    model.set_row_data(index as usize, row);
                }
            }
        }
    });
    ui.on_close_wave_settings({
        let app = app.clone();
        move || {
            if let Some(ui) = app.ui.upgrade() {
                app.close_wave_settings(&ui);
            }
        }
    });
    ui.on_apply_wave_settings({
        let app = app.clone();
        move |reset| app.apply_wave_settings(reset)
    });
    ui.on_open_settings({
        let window = ui.as_weak();
        move || {
            if let Some(ui) = window.upgrade() {
                ui.set_settings_open(true);
            }
        }
    });
    ui.on_close_settings({
        let window = ui.as_weak();
        move || {
            if let Some(ui) = window.upgrade() {
                ui.set_settings_open(false);
            }
        }
    });
    ui.on_toggle_lyrics_align({
        let app = app.clone();
        move |enabled| {
            app.state.borrow_mut().align_lyrics = enabled;
            let _ = session::save_align_lyrics(enabled);
            if let Some(ui) = app.ui.upgrade() {
                ui.set_lyrics_align(enabled);
            }
        }
    });
    ui.on_toggle_align_generate({
        let app = app.clone();
        move |enabled| {
            app.state.borrow_mut().align_generate = enabled;
            let _ = session::save_align_generate(enabled);
            if let Some(ui) = app.ui.upgrade() {
                ui.set_align_generate(enabled);
            }
        }
    });
    ui.on_home_card({
        let window = ui.as_weak();
        let app = app.clone();
        move |kind, index| {
            if let Some(ui) = window.upgrade() {
                match kind {
                    0 | 5 => ui.invoke_play(index),
                    1 => ui.invoke_open_playlist(index),
                    2 => ui.invoke_open_artist(index),
                    3 | 4 | 7 | 8 | 12..=19 | 21 | 22 => app.open_home_entry(index as usize),
                    _ => {}
                }
            }
        }
    });
    ui.on_home_concert_purchase({
        let app = app.clone();
        move |index| app.open_concert_purchase(index as usize)
    });
    ui.on_home_merch_favorite({
        let app = app.clone();
        move |index| app.toggle_product_favorite(index as usize)
    });
    ui.on_home_merch_share({
        let app = app.clone();
        move |index| app.copy_product(index as usize)
    });
    ui.on_home_action({
        let app = app.clone();
        move |shelf, action| app.home_action(shelf as usize, action as usize)
    });
    ui.on_home_banner_selected({
        let app = app.clone();
        move |shelf, index| app.select_home_banner(shelf as usize, index as usize)
    });
    ui.on_home_visible({
        let app = app.weak_self.clone();
        move |first, end| {
            let Some(app) = app.upgrade() else { return };
            let span = first.max(0) as usize..end.max(0) as usize;
            if app.pending_home_viewport.replace(Some(span)).is_some() {
                return;
            }
            let app = app.weak_self.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = app.upgrade() {
                    if let Some(span) = app.pending_home_viewport.take() {
                        app.update_home_covers(span);
                    }
                }
            });
        }
    });
    ui.on_open_track_artists({
        let app = app.clone();
        move |index| app.open_track_artists(index)
    });
    ui.on_open_queue_track_artists({
        let app = app.clone();
        move |index| {
            let track = app
                .state
                .borrow()
                .queue
                .entries()
                .nth(index as usize)
                .cloned();
            if let Some(track) = track {
                app.open_artist_credits(&track);
            }
        }
    });
    ui.on_choose_track_artist({
        let app = app.clone();
        move |index| {
            let route = {
                let state = app.state.borrow();
                state
                    .track_artists
                    .get(index as usize)
                    .cloned()
                    .map(|artist| Route::Artist(artist, Box::new(state.route.clone())))
            };
            if let Some(route) = route {
                app.navigate_from_artist_link(route);
            }
        }
    });
    ui.on_close_artist_picker({
        let app = app.clone();
        move || {
            app.state.borrow_mut().track_artists.clear();
            if let Some(ui) = app.ui.upgrade() {
                ui.set_artist_choices(ModelRc::default());
            }
        }
    });
    ui.on_artists_visible({
        let app = app.weak_self.clone();
        move |first, end| {
            let app = app.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = app.upgrade() {
                    app.update_artist_covers(first.max(0) as usize..end.max(0) as usize);
                }
            });
        }
    });
    ui.on_open_contact({
        let app = app.clone();
        move |index| {
            let route = {
                let state = app.state.borrow();
                match state.route {
                    Route::Friends => state
                        .friends
                        .get(index as usize)
                        .cloned()
                        .map(Route::Friend),
                    Route::Conversations => state
                        .conversations
                        .get(index as usize)
                        .cloned()
                        .map(Route::Attachments),
                    _ => None,
                }
            };
            if let Some(route) = route {
                app.open(route);
            }
        }
    });
    ui.on_playlist_visible({
        let app = app.weak_self.clone();
        move |first, end| {
            let app = app.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = app.upgrade() {
                    app.update_visible_covers(first.max(0) as usize..end.max(0) as usize, true);
                }
            });
        }
    });
    ui.on_tracks_visible({
        let app = app.weak_self.clone();
        move |first, end| {
            let app = app.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = app.upgrade() {
                    app.update_visible_covers(first.max(0) as usize..end.max(0) as usize, false);
                }
            });
        }
    });
    ui.on_edit_playlist({
        let app = app.clone();
        move |create| {
            let Some(ui) = app.ui.upgrade() else { return };
            let state = app.state.borrow();
            match (&state.route, create) {
                (Route::Playlists { albums: false }, true) => {
                    ui.set_editor_title(SharedString::default());
                    ui.set_editor_description(SharedString::default());
                    ui.set_editor_hidden(false);
                }
                (Route::Playlist(playlist, _), false) if ui.get_can_edit_playlist() => {
                    ui.set_editor_title(playlist.title.as_str().into());
                    ui.set_editor_description(playlist.description.as_str().into());
                    ui.set_editor_hidden(playlist.no_discover);
                }
                _ => return,
            }
            ui.set_editor_message(SharedString::default());
            ui.set_editor_track_count(0);
            ui.set_editor_mode(if create { 1 } else { 2 });
        }
    });
    ui.on_save_playlist({
        let app = app.clone();
        move |title, description, hidden| {
            app.change_playlist(Some(PlaylistDraft {
                title: title.trim().to_owned(),
                description: description.to_string(),
                hidden,
            }));
        }
    });
    ui.on_open_generator({
        let app = app.clone();
        move || app.open_generator()
    });
    ui.on_generate_playlist({
        let app = app.clone();
        move |title, description, hidden, depth| {
            app.generate_playlist(
                PlaylistDraft {
                    title: title.trim().to_owned(),
                    description: description.to_string(),
                    hidden,
                },
                depth.clamp(1, 100) as usize,
            );
        }
    });
    ui.on_cancel_generator({
        let app = app.clone();
        move || {
            let Some(ui) = app.ui.upgrade() else { return };
            if let Some(generation) = app.generation.borrow().as_ref() {
                if generation.cancel() {
                    ui.set_generator_can_cancel(false);
                    ui.set_editor_message("Отменяем генерацию…".into());
                }
            } else {
                ui.set_editor_mode(0);
            }
        }
    });
    ui.on_delete_playlist({
        let app = app.clone();
        move || app.change_playlist(None)
    });
    ui.on_add_track({
        let app = app.clone();
        move |index| {
            let track = app.state.borrow().tracks.get(index as usize).cloned();
            if let Some(track) = track {
                app.edit_library_track(track, false);
            }
        }
    });
    ui.on_toggle_now_like({
        let app = app.clone();
        move || {
            let track = app.state.borrow().current.clone();
            if let Some(track) = track {
                app.edit_library_track(track, true);
            }
        }
    });
    ui.on_remove_track({
        let app = app.clone();
        move |index| {
            let Some(ui) = app.ui.upgrade() else { return };
            let mut state = app.state.borrow_mut();
            let editor_mode = match (&state.route, &state.session) {
                (Route::Library, Some(_)) => 4,
                (Route::Playlist(playlist, _), Some((_, profile)))
                    if playlist.editable_by(profile.id) =>
                {
                    5
                }
                _ => return,
            };
            if let Some(track) = state.tracks.get(index as usize).cloned() {
                ui.set_editor_title(track.title.as_str().into());
                ui.set_editor_message(SharedString::default());
                state.pending_delete = vec![track];
                ui.set_editor_mode(editor_mode);
            }
        }
    });
    ui.on_remove_selected_tracks({
        let app = app.clone();
        move || app.confirm_remove_selection()
    });
    ui.on_close_removal_result({
        let app = app.clone();
        move || {
            let Some(ui) = app.ui.upgrade() else { return };
            let route = app.state.borrow().route.clone();
            if ui.get_editor_mode() == 7 {
                match route {
                    Route::Playlist(..) => app.open_collection(route, ui.get_playlist_cover()),
                    Route::Library => app.open(route),
                    _ => {}
                }
            }
        }
    });
    ui.on_confirm_track_removal({
        let app = app.clone();
        move || {
            let Some(ui) = app.ui.upgrade() else { return };
            if matches!(ui.get_editor_mode(), 6 | 8) {
                app.remove_selected_tracks();
                return;
            }
            let track = app.state.borrow().pending_delete.first().cloned();
            if let Some(track) = track {
                app.remove_track(track);
            }
        }
    });
    ui.on_load_more({
        let app = app.clone();
        move || app.load()
    });
    ui.on_play({
        let app = app.clone();
        move |index| app.play_row(index as usize)
    });
    ui.on_play_queued({
        let app = app.clone();
        move |index| {
            app.state.borrow_mut().queue_failures.consecutive = 0;
            app.play(index as usize);
        }
    });
    ui.on_cycle_repeat({
        let app = app.clone();
        move || {
            let mut state = app.state.borrow_mut();
            let mode = state.queue.cycle_mode();
            let _ = session::save_playback_mode(mode.as_setting());
            if let Some(ui) = app.ui.upgrade() {
                ui.set_repeat_mode(repeat_mode_ui(mode));
                update_queue(&ui, &state.queue);
            }
        }
    });
    ui.on_copy_track_link({
        let app = app.clone();
        move |index| {
            let Some(ui) = app.ui.upgrade() else { return };
            let state = app.state.borrow();
            let track = if index < 0 {
                state.current.as_ref()
            } else {
                state.tracks.get(index as usize)
            };
            if let Some(track) = track {
                let url = format!("https://vk.ru/audio{}", track.full_id());
                ui.set_message(
                    if clipboard_win::set_clipboard_string(&url).is_ok() {
                        "Ссылка скопирована"
                    } else {
                        "Не удалось скопировать ссылку"
                    }
                    .into(),
                );
            }
        }
    });
    ui.on_download_track({
        let app = app.clone();
        move |index, reuse_folder| app.download_track(index, reuse_folder)
    });
    ui.on_toggle_track_selection({
        let app = app.clone();
        move |index, extend| app.toggle_track_selection(index as usize, extend)
    });
    ui.on_clear_track_selection({
        let app = app.clone();
        move || app.clear_track_selection()
    });
    ui.on_download_selection({
        let app = app.clone();
        move |reuse_folder| {
            let tracks = {
                let state = app.state.borrow();
                state
                    .track_selection
                    .tracks(&state.tracks)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if !tracks.is_empty() {
                app.start_download(download::Source::Selected(tracks), reuse_folder);
            }
        }
    });
    ui.on_add_selection_to_library({
        let app = app.clone();
        move || {
            let tracks = {
                let state = app.state.borrow();
                state
                    .track_selection
                    .tracks(&state.tracks)
                    .cloned()
                    .collect()
            };
            app.edit_library_tracks(tracks, false, true);
        }
    });
    ui.on_download_collection({
        let app = app.clone();
        move || {
            let playlist = match &app.state.borrow().route {
                Route::Playlist(playlist, _) | Route::Album(playlist, _) => Some(playlist.clone()),
                _ => None,
            };
            if let Some(playlist) = playlist {
                app.start_download(download::Source::Playlist(playlist), false);
            }
        }
    });
    ui.on_cancel_download({
        let app = app.clone();
        move || {
            if let Some(current) = app
                .downloads
                .borrow()
                .current
                .as_ref()
                .filter(|job| job.visible)
            {
                current.control.cancel();
                if let Some(ui) = app.ui.upgrade() {
                    ui.set_download_stopping(true);
                    ui.set_download_paused(false);
                    ui.set_download_status("Останавливаем скачивание…".into());
                }
            }
        }
    });
    ui.on_pause_download({
        let app = app.clone();
        move || {
            if let Some(job) = app
                .downloads
                .borrow()
                .current
                .as_ref()
                .filter(|job| job.visible && job.can_pause && !job.control.is_cancelled())
            {
                if let Some(ui) = app.ui.upgrade() {
                    ui.set_download_paused(job.control.toggle_pause());
                }
            }
        }
    });
    ui.on_remove_download({
        let app = app.clone();
        move |index| {
            if let Ok(index) = usize::try_from(index) {
                app.downloads.borrow_mut().pending.remove(index);
                if let Some(ui) = app.ui.upgrade() {
                    app.update_download_list(&ui);
                }
            }
        }
    });
    ui.on_toggle_track_dislike({
        let app = app.clone();
        move |index| app.toggle_track_dislike(index)
    });
    ui.on_toggle_skip_artist({
        let app = app.clone();
        move |index| app.toggle_skip_artist(index)
    });
    ui.on_open_track_album({
        let app = app.clone();
        move |index| {
            let route = {
                let state = app.state.borrow();
                let track = if index < 0 {
                    state.current.as_ref()
                } else {
                    state.tracks.get(index as usize)
                };
                track
                    .and_then(|track| track.album.as_ref())
                    .and_then(|album| album.playlist())
                    .map(|playlist| Route::Album(playlist, Box::new(state.route.clone())))
            };
            if let Some(route) = route {
                app.open_collection(route, slint::Image::default());
            }
        }
    });
    ui.on_open_similar_tracks({
        let app = app.clone();
        move |index| {
            let route = {
                let state = app.state.borrow();
                let track = if index < 0 {
                    state.current.as_ref()
                } else {
                    state.tracks.get(index as usize)
                };
                track
                    .cloned()
                    .map(|track| Route::Similar(track, Box::new(state.route.clone())))
            };
            if let Some(route) = route {
                app.open_collection(route, slint::Image::default());
            }
        }
    });
    ui.on_pick_playlist({
        let app = app.clone();
        move |index| app.open_picker(index)
    });
    ui.on_pick_playlist_for_selection({
        let app = app.clone();
        move || {
            let audio_ids = {
                let state = app.state.borrow();
                state.track_selection.audio_ids(&state.tracks)
            };
            if !audio_ids.is_empty() {
                let label = format!("Выбранные треки · {}", audio_ids.len());
                app.open_picker_for(audio_ids, label);
            }
        }
    });
    ui.on_picker_load({
        let app = app.clone();
        move || app.load_picker()
    });
    ui.on_picker_create({
        let app = app.clone();
        move || app.create_from_picker()
    });
    ui.on_picker_add({
        let app = app.clone();
        move |index| app.add_from_picker(index as usize)
    });
    ui.on_picker_close({
        let app = app.clone();
        move || {
            if let Some(ui) = app.ui.upgrade() {
                if !ui.get_picker_busy() {
                    app.dismiss_picker(&ui);
                }
            }
        }
    });
    ui.on_previous({
        let app = app.clone();
        move || {
            let index = {
                let mut state = app.state.borrow_mut();
                state.queue_failures.consecutive = 0;
                if state.wave.is_some() {
                    state.queue.previous_loaded()
                } else {
                    state.queue.previous()
                }
            };
            if let Some(index) = index {
                app.play(index);
            }
        }
    });
    ui.on_next({
        let app = app.clone();
        move || {
            app.state.borrow_mut().queue_failures.consecutive = 0;
            app.advance_queue(false);
        }
    });
    ui.on_pause({
        let app = app.clone();
        move || app.toggle_pause()
    });
    ui.on_toggle_broadcast({
        let app = app.clone();
        move || app.toggle_broadcast()
    });
    ui.on_toggle_fullscreen({
        let app = app.clone();
        move || {
            let Some(ui) = app.ui.upgrade() else { return };
            let open = !ui.get_fullscreen_player();
            ui.set_fullscreen_player(open);
            ui.window().set_fullscreen(open);
            if open {
                let state = app.state.borrow();
                if let (Some((vk, _)), Some(track)) = (&state.session, &state.current) {
                    if let Some(url) = track.cover_url(true) {
                        app.fetch_cover(
                            vk,
                            url.to_owned(),
                            440,
                            &app.audio_request,
                            |ui, cover| {
                                if ui.get_fullscreen_player() {
                                    ui.set_now_cover(cover);
                                }
                            },
                        );
                    }
                }
            }
        }
    });
    ui.on_toggle_lyrics({
        let app = app.clone();
        move || {
            let Some(ui) = app.ui.upgrade() else { return };
            let open = !ui.get_lyrics_open();
            ui.set_lyrics_open(open);
            if open {
                ui.set_queue_open(false);
                if ui.get_lyrics_rows().row_count() == 0 {
                    app.load_lyrics();
                }
            }
        }
    });
    ui.on_lyrics_visibility_changed({
        let app = app.clone();
        move || {
            if app.ui.upgrade().is_some_and(|ui| ui.get_playing()) {
                app.watch_progress();
            }
        }
    });
    ui.on_choose_lyrics_source({
        let app = app.clone();
        move |source| {
            let Some(ui) = app.ui.upgrade() else { return };
            if !(0..=3).contains(&source) || ui.get_lyrics_source() == source {
                return;
            }
            ui.set_lyrics_source(source);
            let _ = session::save_lyrics_source(source);
            ui.set_lyrics_rows(ModelRc::default());
            ui.set_lyrics_words(ModelRc::default());
            ui.set_lyrics_active(-1);
            ui.set_lyrics_fill(0.0);
            ui.set_lyrics_timed(false);
            app.state.borrow_mut().lyrics.clear();
            app.load_lyrics();
        }
    });
    ui.on_seek({
        let app = app.clone();
        move |value| app.seek(value)
    });
    ui.on_seek_lyric({
        let app = app.clone();
        move |index| {
            let progress = {
                let state = app.state.borrow();
                let duration = state.current.as_ref().map_or(0, |track| track.duration);
                state
                    .lyrics
                    .get(index as usize)
                    .filter(|_| duration > 0)
                    .map(|line| line.begin as f32 / (duration as f32 * 1000.0))
            };
            if let Some(progress) = progress {
                app.seek(progress);
            }
        }
    });
    ui.on_volume_changed({
        let app = app.clone();
        move |value| app.state.borrow().audio.set_volume(value)
    });
    app.update_accounts(ui);
    if session::has_saved_session() {
        app.login(session::restore, false);
    }
}

impl Controller {
    fn current_account(&self) -> Option<i64> {
        self.state
            .borrow()
            .session
            .as_ref()
            .map(|(_, profile)| profile.id)
    }

    fn update_accounts(&self, ui: &AppWindow) {
        let active = self.current_account();
        match session::list_accounts() {
            Ok(accounts) => {
                ui.set_accounts(ModelRc::new(VecModel::from(
                    accounts
                        .into_iter()
                        .map(|account| AccountRow {
                            id: account.id.to_string().into(),
                            name: account.name.into(),
                            active: active == Some(account.id),
                        })
                        .collect::<Vec<_>>(),
                )));
            }
            Err(_) => {
                ui.set_accounts(ModelRc::default());
                ui.set_accounts_message("Не удалось открыть список аккаунтов".into());
            }
        }
    }

    fn start_qr(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let request = next_request(&self.request);
        let (send, receive) = mpsc::channel();
        self.qr_codes.replace(Some(send));
        ui.set_qr_open(true);
        ui.set_qr_needs_code(false);
        ui.set_qr_status("Получаем QR-код…".into());
        ui.set_qr_image(slint::Image::default());

        let target = self.ui.clone();
        let current = self.request.clone();
        self.submit(
            &self.network,
            request,
            self.request.clone(),
            move || {
                qr::run(receive, |event| {
                    let current = current.clone();
                    let _ = target.upgrade_in_event_loop(move |ui| {
                        if current.load(Ordering::Relaxed) == request {
                            show_qr_event(&ui, event);
                        }
                    });
                })
            },
            |app, ui, result| {
                app.qr_codes.borrow_mut().take();
                ui.set_qr_needs_code(false);
                match result {
                    Ok(Some(login)) => {
                        ui.set_qr_status("Проверяем профиль…".into());
                        let token = login.token;
                        let web_session = login.web_session;
                        app.login(
                            move || Ok(session::SavedSession::new(token, Some(web_session))),
                            false,
                        );
                    }
                    Ok(None) => {}
                    Err(error) => ui.set_qr_status(error.to_string().into()),
                }
            },
        );
    }

    fn login(
        &self,
        restore: impl FnOnce() -> Result<session::SavedSession> + Send + 'static,
        import_cookies: bool,
    ) {
        let Some(ui) = self.ui.upgrade() else { return };
        let request = next_request(&self.request);
        ui.set_busy(true);
        ui.set_message(SharedString::default());
        ui.set_accounts_message(SharedString::default());
        self.submit(
            &self.network,
            request,
            self.request.clone(),
            move || {
                let saved = restore()?;
                let mut vk = Vk::new(saved.token)?;
                if let Some(user_id) = saved.user_id {
                    vk.set_user_id(user_id);
                }
                vk.set_web_session(saved.web_session);
                let profile = vk.profile()?;
                crate::web::ensure_same_account(saved.user_id, Some(profile.id))?;
                vk.set_user_id(profile.id);
                vk.set_catalog_device(session::legacy_device_id(profile.id));
                if import_cookies {
                    vk.set_web_session(session::import_legacy_web_session(profile.id));
                }
                let library_marks = session::LibraryMarks::restore(profile.id);
                Ok((vk, profile, library_marks))
            },
            |app, ui, result| {
                ui.set_busy(false);
                match result {
                    Ok((vk, profile, library_marks)) => {
                        if app.current_account().is_some() {
                            app.reset_session();
                        }
                        let name = profile.name();
                        let storage_error = vk.remember_session(&name).err();
                        ui.set_profile(name.into());
                        let broadcast = session::restore_broadcast(profile.id);
                        {
                            let mut state = app.state.borrow_mut();
                            state.session = Some((vk, profile));
                            state.broadcast = broadcast;
                            state.library_marks = library_marks;
                        }
                        ui.set_broadcast_active(broadcast);
                        ui.set_qr_open(false);
                        ui.set_qr_image(slint::Image::default());
                        ui.set_signed_in(true);
                        ui.set_accounts_open(false);
                        app.update_accounts(&ui);
                        app.open(Route::Library);
                        if storage_error.is_some() {
                            ui.set_message("Вход выполнен. Windows не сохранила сессию.".into());
                        }
                    }
                    Err(error) => {
                        if ui.get_qr_open() {
                            ui.set_qr_status(error.to_string().into());
                        } else if ui.get_accounts_open() {
                            ui.set_accounts_message(error.to_string().into());
                        } else {
                            ui.set_message(error.to_string().into());
                        }
                    }
                }
            },
        );
    }

    fn logout(&self) {
        let account = self.current_account();
        self.reset_session();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_accounts_open(false);
            let failed = account.is_some_and(|id| session::forget_account(id).is_err());
            self.update_accounts(&ui);
            ui.set_message(if failed {
                "Не удалось удалить сохранённый вход".into()
            } else {
                SharedString::default()
            });
        }
    }

    fn reset_session(&self) {
        if let Some(generation) = self.generation.borrow_mut().take() {
            generation.cancel();
        }
        self.downloads.borrow_mut().reset();
        next_request(&self.request);
        next_request(&self.audio_request);
        next_request(&self.media_controls);
        next_request(&self.lyrics_request);
        next_request(&self.queue_request);
        next_request(&self.library_edit_request);
        next_request(&self.wave_request);
        next_request(&self.wave_tail_request);
        next_request(&self.wave_settings_request);
        next_request(&self.artwork_request);
        next_request(&self.grid_request);
        next_request(&self.broadcast_request);
        self.timer.stop();
        if let Some((vk, _)) = &self.state.borrow().session {
            vk.stop_remembering_session();
        }
        {
            let mut state = self.state.borrow_mut();
            let mode = state.queue.mode();
            state.home_cover_requests.retain_visible(0..0);
            *state = State {
                download_folder: state.download_folder.take(),
                skipped_performers: std::mem::take(&mut state.skipped_performers),
                align_lyrics: state.align_lyrics,
                align_generate: state.align_generate,
                ..State::default()
            };
            state.queue.set_mode(mode);
            if let Some(ui) = self.ui.upgrade() {
                state.audio.set_volume(ui.get_volume());
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            self.close_wave_settings(&ui);
            self.close_picker(&ui);
            ui.set_signed_in(false);
            ui.set_settings_open(false);
            ui.set_editor_mode(0);
            ui.set_editor_busy(false);
            ui.set_download_busy(false);
            ui.set_download_stopping(false);
            ui.set_download_paused(false);
            ui.set_download_can_pause(false);
            ui.set_download_list_open(false);
            ui.set_download_status(SharedString::default());
            self.update_download_list(&ui);
            ui.set_fullscreen_player(false);
            ui.window().set_fullscreen(false);
            ui.set_busy(false);
            ui.set_playing(false);
            ui.set_broadcast_active(false);
            ui.set_progress(0.0);
            ui.set_active_row(-1);
            ui.set_queue_open(false);
            ui.set_lyrics_open(false);
            ui.set_lyrics_rows(ModelRc::default());
            ui.set_lyrics_timed(false);
            ui.set_queue_rows(ModelRc::default());
            ui.set_queue_current(-1);
            ui.set_repeat_mode(repeat_mode_ui(self.state.borrow().queue.mode()));
            ui.set_track_time("0:00".into());
            ui.set_track_length("0:00".into());
            ui.set_now_title(SharedString::default());
            ui.set_now_artist(SharedString::default());
            ui.set_now_cover(slint::Image::default());
            ui.set_now_has_album(false);
            ui.set_now_has_artists(false);
            ui.set_now_liked(false);
            ui.set_now_disliked(false);
            ui.set_now_skip_artist(false);
            ui.set_like_busy(false);
            ui.set_artist_choices(ModelRc::default());
            ui.set_playlist_cover(slint::Image::default());
            ui.set_tracks(ModelRc::default());
            ui.set_selected_track_count(0);
            ui.set_track_pick_mode(false);
            ui.set_playlists(ModelRc::default());
            ui.set_artists(ModelRc::default());
            ui.set_home_shelves(ModelRc::default());
            ui.set_wave_loading(false);
        }
    }

    fn open_search_landing(&self) {
        let previous = self.state.borrow().route.clone();
        if !matches!(previous, Route::SearchLanding(_)) {
            self.open(Route::SearchLanding(Box::new(previous)));
        }
    }

    fn open(&self, route: Route) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.close_picker(&ui);
        self.close_wave_settings(&ui);
        next_request(&self.request);
        next_request(&self.artwork_request);
        next_request(&self.grid_request);
        let (page, heading, description) = match &route {
            Route::Library => (0, "Моя музыка", ""),
            Route::Home => (14, "Главная", ""),
            Route::HomeSection(_, title, _) => (15, title.as_str(), ""),
            Route::Playlists { albums: false } => (1, "Мои плейлисты", ""),
            Route::Playlists { albums: true } => (4, "Плейлисты", ""),
            Route::Search(query) => (2, "Результаты поиска", query.as_str()),
            Route::CollectionSearch(query) => (11, "Результаты поиска", query.as_str()),
            Route::ArtistSearch(query) => (12, "Результаты поиска", query.as_str()),
            Route::SearchLanding(_) => (16, "Поиск", ""),
            Route::SuggestionSearch { query, .. } => (17, "Результаты поиска", query.as_str()),
            Route::Artist(artist, _) => (13, artist.name.as_str(), ""),
            Route::ArtistTracks(artist, ..) => (18, "Все треки", artist.name.as_str()),
            Route::Playlist(playlist, _) | Route::Album(playlist, _) => {
                (3, playlist.title.as_str(), playlist.description.as_str())
            }
            Route::Friends => (5, "Музыка друзей", ""),
            Route::Friend(_) => (8, "Музыка друга", ""),
            Route::ForYou => (7, "Для Вас", ""),
            Route::Conversations => (6, "Вложения", ""),
            Route::Attachments(conversation) => (9, conversation.title.as_str(), "Аудиовложения"),
            Route::Similar(track, _) => (10, track.title.as_str(), track.artist.as_str()),
        };
        ui.set_page(page);
        ui.set_heading(if let Route::Friend(friend) = &route {
            friend.name().into()
        } else if let Route::Similar(track, _) = &route {
            format!("Похоже на «{}»", track.title).into()
        } else {
            heading.into()
        });
        ui.set_description(description.into());
        match &route {
            Route::Search(query)
            | Route::CollectionSearch(query)
            | Route::ArtistSearch(query)
            | Route::SuggestionSearch { query, .. } => ui.set_search_query(query.as_str().into()),
            Route::SearchLanding(_) => ui.set_search_query(SharedString::default()),
            _ => {}
        }
        ui.set_tracks(ModelRc::default());
        ui.set_selected_track_count(0);
        ui.set_track_pick_mode(false);
        ui.set_playlists(ModelRc::default());
        ui.set_artists(ModelRc::default());
        ui.set_home_shelves(ModelRc::default());
        ui.set_artist_choices(ModelRc::default());
        ui.set_contacts(ModelRc::default());
        ui.set_playlist_cover(slint::Image::default());
        ui.set_more(false);
        ui.set_active_row(-1);
        {
            let mut state = self.state.borrow_mut();
            ui.set_playlist_origin(match route {
                Route::Playlist(_, PlaylistOrigin::Saved) => 4,
                Route::Playlist(_, PlaylistOrigin::Mine) => 1,
                Route::Playlist(_, PlaylistOrigin::Search(_)) => 11,
                Route::Playlist(_, PlaylistOrigin::Section(ref previous)) => {
                    match previous.as_ref() {
                        Route::Home => 14,
                        Route::HomeSection(..) => 15,
                        Route::SearchLanding(_) => 16,
                        Route::SuggestionSearch { .. } => 17,
                        _ => 13,
                    }
                }
                Route::Playlist(_, PlaylistOrigin::Home) => 14,
                _ => -1,
            });
            ui.set_can_edit_playlist(matches!((&route, &state.session), (Route::Playlist(playlist, _), Some((_, profile))) if playlist.owned_by(profile.id)));
            ui.set_can_remove_playlist_track(matches!((&route, &state.session), (Route::Playlist(playlist, _), Some((_, profile))) if playlist.editable_by(profile.id)));
            ui.set_editor_mode(0);
            ui.set_editor_busy(false);
            state.route = route;
            state.home_cover_requests.retain_visible(0..0);
            state.tracks.clear();
            state.track_selection = TrackSelection::default();
            state.playlists.clear();
            state.artists.clear();
            state.home_seen.clear();
            state.home_entries.clear();
            state.track_artists.clear();
            state.friends.clear();
            state.conversations.clear();
            state.next_offset = 0;
            state.next_attachment = None;
            state.catalog = CatalogPagination::default();
            state.visible_covers = 0..0;
            state.pending_delete.clear();
        }
        self.load();
    }

    fn open_picker(&self, index: i32) {
        let state = self.state.borrow();
        let track = if index < 0 {
            state.current.as_ref()
        } else {
            state.tracks.get(index as usize)
        };
        let Some(track) = track else { return };
        let id = track.full_id();
        let label = format!("{} — {}", track.artist, track.title);
        drop(state);
        self.open_picker_for(vec![id], label);
    }

    fn open_picker_for(&self, audio_ids: Vec<String>, label: String) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_picker_open() {
            return;
        }
        ui.set_picker_track(label.into());
        ui.set_picker_can_create(true);
        self.state.borrow_mut().picker = Some(PlaylistPicker {
            audio_ids,
            rows: Vec::new(),
            offset: 0,
            refresh_on_close: None,
        });
        ui.set_picker_open(true);
        self.load_picker();
    }

    fn current_playlist_route(&self, key: (i64, i64)) -> Option<Route> {
        let state = self.state.borrow();
        match &state.route {
            Route::Playlist(playlist, _) if (playlist.owner_id, playlist.id) == key => {
                Some(state.route.clone())
            }
            _ => None,
        }
    }

    fn dismiss_picker(&self, ui: &AppWindow) {
        let refresh = self
            .state
            .borrow()
            .picker
            .as_ref()
            .and_then(|picker| picker.refresh_on_close);
        if let Some(route) = refresh.and_then(|key| self.current_playlist_route(key)) {
            self.open_collection(route, ui.get_playlist_cover());
        } else {
            self.close_picker(ui);
        }
    }

    fn close_picker(&self, ui: &AppWindow) {
        next_request(&self.picker_request);
        self.state.borrow_mut().picker = None;
        ui.set_picker_open(false);
        ui.set_picker_can_create(false);
        ui.set_picker_busy(false);
        ui.set_picker_more(false);
        ui.set_picker_rows(ModelRc::default());
        ui.set_picker_message(SharedString::default());
    }

    fn create_from_picker(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.get_picker_open() || ui.get_picker_busy() || ui.get_editor_mode() != 0 {
            return;
        }
        let state = self.state.borrow();
        let Some(picker) = state
            .picker
            .as_ref()
            .filter(|picker| picker.refresh_on_close.is_none())
        else {
            return;
        };
        ui.set_editor_track_count(picker.audio_ids.len() as i32);
        ui.set_editor_title(SharedString::default());
        ui.set_editor_description(SharedString::default());
        ui.set_editor_hidden(false);
        ui.set_editor_message(SharedString::default());
        ui.set_editor_mode(1);
    }

    fn load_picker(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_picker_busy() {
            return;
        }
        let (vk, owner, offset) = {
            let state = self.state.borrow();
            let (Some((vk, profile)), Some(picker)) = (&state.session, &state.picker) else {
                return;
            };
            if picker.refresh_on_close.is_some() {
                return;
            }
            (vk.clone(), profile.id, picker.offset)
        };
        ui.set_picker_busy(true);
        ui.set_picker_message("Загружаем плейлисты…".into());
        let request = next_request(&self.picker_request);
        self.submit(
            &self.network,
            request,
            self.picker_request.clone(),
            move || vk.editable_playlists(owner, offset),
            |app, ui, result| {
                ui.set_picker_busy(false);
                match result {
                    Ok(page) => {
                        let mut state = app.state.borrow_mut();
                        let Some(picker) = &mut state.picker else {
                            return;
                        };
                        picker.rows.extend(page.rows);
                        picker.offset = page.next_offset;
                        let rows = picker
                            .rows
                            .iter()
                            .map(|row| row.title.as_str().into())
                            .collect::<Vec<_>>();
                        ui.set_picker_message(if rows.is_empty() && !page.more {
                            "Нет плейлистов, доступных для редактирования".into()
                        } else {
                            SharedString::default()
                        });
                        ui.set_picker_rows(ModelRc::new(VecModel::from(rows)));
                        ui.set_picker_more(page.more);
                    }
                    Err(error) => {
                        ui.set_picker_more(true);
                        ui.set_picker_message(error.to_string().into());
                    }
                }
            },
        );
    }

    fn add_from_picker(&self, index: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_picker_busy() {
            return;
        }
        let (vk, audio_ids, playlist) = {
            let state = self.state.borrow();
            let (Some((vk, _)), Some(picker)) = (&state.session, &state.picker) else {
                return;
            };
            let Some(playlist) = picker.rows.get(index) else {
                return;
            };
            (vk.clone(), picker.audio_ids.clone(), playlist.clone())
        };
        let requested = audio_ids.len();
        ui.set_picker_busy(true);
        ui.set_picker_message(if requested == 1 {
            "Добавляем трек…".into()
        } else {
            format!("Добавляем выбранные треки · {requested}").into()
        });
        let request = next_request(&self.picker_request);
        self.submit(
            &self.network,
            request,
            self.picker_request.clone(),
            move || {
                let added = vk.add_to_playlist(&playlist, &audio_ids)?;
                Ok((playlist, added, requested))
            },
            |app, ui, result| match result {
                Ok((playlist, added, requested)) => {
                    let key = (playlist.owner_id, playlist.id);
                    if added < requested {
                        if let Some(picker) = &mut app.state.borrow_mut().picker {
                            picker.rows.clear();
                            picker.refresh_on_close = Some(key);
                        }
                        ui.set_picker_rows(ModelRc::default());
                        ui.set_picker_can_create(false);
                        ui.set_picker_more(false);
                        ui.set_picker_busy(false);
                        ui.set_picker_message(
                            format!(
                                "VK подтвердил добавление {added} из {requested} в «{}»",
                                playlist.title
                            )
                            .into(),
                        );
                    } else if let Some(route) = app.current_playlist_route(key) {
                        app.open_collection(route, ui.get_playlist_cover());
                    } else {
                        app.close_picker(ui);
                        ui.set_message(
                            if requested == 1 {
                                format!("Трек добавлен в «{}»", playlist.title)
                            } else {
                                format!("«{}» · добавлено {added} из {requested}", playlist.title)
                            }
                            .into(),
                        );
                    }
                }
                Err(error) => {
                    ui.set_picker_busy(false);
                    ui.set_picker_message(error.to_string().into());
                }
            },
        );
    }

    fn open_collection(&self, route: Route, cover: slint::Image) {
        let url = match &route {
            Route::Playlist(playlist, _) | Route::Album(playlist, _) => playlist.cover_url(),
            Route::Similar(track, _) => track.cover_url(true),
            Route::Artist(artist, _) => artist.cover_url(220),
            _ => return,
        }
        .map(str::to_owned);
        self.open(route);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_queue_open(false);
            ui.set_lyrics_open(false);
            let missing = cover.size().width == 0;
            ui.set_playlist_cover(cover);
            if let (true, Some(url), Some((vk, _))) = (missing, url, &self.state.borrow().session) {
                self.fetch_cover(vk, url, 220, &self.artwork_request, |ui, cover| {
                    ui.set_playlist_cover(cover);
                });
            }
        }
    }

    fn open_track_artists(&self, index: i32) {
        let track = {
            let state = self.state.borrow();
            if index < 0 {
                state.current.clone()
            } else {
                state.tracks.get(index as usize).cloned()
            }
        };
        if let Some(track) = track {
            self.open_artist_credits(&track);
        }
    }

    fn open_artist_credits(&self, track: &Track) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        let mut seen = HashSet::new();
        let artists: Vec<_> = track
            .artists()
            .filter(|(artist, _)| seen.insert(artist.id.as_str()))
            .map(|(artist, featured)| (artist.clone(), featured))
            .collect();
        match artists.as_slice() {
            [] => {
                let name = track.artist.trim();
                if !name.is_empty() {
                    drop(state);
                    self.navigate_from_artist_link(Route::ArtistSearch(name.to_owned()));
                }
            }
            [(artist, _)] => {
                let route = Route::Artist(artist.clone(), Box::new(state.route.clone()));
                drop(state);
                self.navigate_from_artist_link(route);
            }
            _ => {
                let rows = artists
                    .iter()
                    .map(|(artist, featured)| {
                        if *featured {
                            format!("{} · приглашённый исполнитель", artist.name).into()
                        } else {
                            artist.name.as_str().into()
                        }
                    })
                    .collect::<Vec<_>>();
                state.track_artists = artists.into_iter().map(|(artist, _)| artist).collect();
                ui.set_artist_choices(ModelRc::new(VecModel::from(rows)));
            }
        }
    }

    fn navigate_from_artist_link(&self, route: Route) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_fullscreen_player() {
            ui.invoke_toggle_fullscreen();
        }
        ui.set_queue_open(false);
        if matches!(route, Route::Artist(..)) {
            self.open_collection(route, slint::Image::default());
        } else {
            self.open(route);
        }
    }

    fn load(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (vk, owner, route, offset, attachment_cursor, catalog_cursor) = {
            let state = self.state.borrow();
            let Some((vk, profile)) = &state.session else {
                return;
            };
            (
                vk.clone(),
                profile.id,
                state.route.clone(),
                state.next_offset,
                state.next_attachment.clone(),
                state.catalog.pending.front().cloned(),
            )
        };
        let request = next_request(&self.request);
        ui.set_busy(true);
        ui.set_message("Загрузка…".into());
        self.submit(
            &self.network,
            request,
            self.request.clone(),
            move || {
                if let (Some(cursor), Some(view)) = (catalog_cursor, route.catalog_view()) {
                    vk.catalog_more(&cursor, view).map(ScreenData::Catalog)
                } else {
                    route.load(&vk, owner, offset, attachment_cursor.as_deref())
                }
            },
            |app, ui, result| {
                ui.set_busy(false);
                match result {
                    Ok(data) => app.apply_data(ui, data),
                    Err(error) => ui.set_message(error.to_string().into()),
                }
            },
        );
    }

    fn apply_data(&self, ui: &AppWindow, data: ScreenData) {
        let mut state = self.state.borrow_mut();
        let (loaded, count, empty_message) = match data {
            ScreenData::Tracks(page) => {
                let loaded = page.items.len();
                append_tracks(ui, &mut state, page.items);
                (loaded, page.count, "Нет треков")
            }
            ScreenData::Playlists(page) => {
                append_playlists(ui, &mut state, page.rows);
                state.next_offset = page.next_offset;
                ui.set_more(page.more);
                ui.set_message(if state.playlists.is_empty() && !page.more {
                    "Нет плейлистов".into()
                } else {
                    SharedString::default()
                });
                return;
            }
            ScreenData::Catalog(page) => {
                state.catalog.advance(page.next);
                append_playlists(ui, &mut state, page.rows);
                append_artists(ui, &mut state, page.artists);
                if !page.tracks.is_empty() {
                    let mut seen: HashSet<_> = state
                        .tracks
                        .iter()
                        .map(|track| (track.owner_id, track.id))
                        .collect();
                    append_tracks(
                        ui,
                        &mut state,
                        page.tracks
                            .into_iter()
                            .filter(|track| seen.insert((track.owner_id, track.id)))
                            .collect(),
                    );
                }
                if state
                    .route
                    .catalog_view()
                    .is_some_and(CatalogView::has_shelves)
                {
                    let mut seen: HashSet<_> = state
                        .home_entries
                        .iter()
                        .map(|row| (row.kind, row.id.clone()))
                        .collect();
                    state.home_entries.extend(
                        page.home_entries
                            .into_iter()
                            .filter(|row| seen.insert((row.kind, row.id.clone()))),
                    );
                    append_home_shelves(ui, &mut state, page.shelves);
                }
                let more = !state.catalog.pending.is_empty();
                ui.set_more(more);
                ui.set_message(
                    if state.home_entries.is_empty()
                        && state.playlists.is_empty()
                        && state.artists.is_empty()
                        && state.tracks.is_empty()
                        && !more
                    {
                        match state.route {
                            Route::ArtistSearch(_) => "Исполнители не найдены",
                            Route::Artist(..) => "Нет треков и альбомов",
                            Route::ArtistTracks(..) => "VK не вернул треки артиста",
                            Route::SearchLanding(_) => "Нет подсказок поиска",
                            Route::SuggestionSearch { .. } => "Ничего не найдено",
                            Route::Home | Route::HomeSection(..) => "VK не вернул разделы каталога",
                            _ => "Плейлисты и альбомы не найдены",
                        }
                        .into()
                    } else {
                        SharedString::default()
                    },
                );
                return;
            }
            ScreenData::Friends(page) => {
                let loaded = page.items.len();
                state.friends.extend(page.items);
                let rows = state
                    .friends
                    .iter()
                    .map(|friend| SharedString::from(friend.name()))
                    .collect::<Vec<_>>();
                ui.set_contacts(ModelRc::new(VecModel::from(rows)));
                (loaded, page.count, "Нет друзей")
            }
            ScreenData::Conversations(page) => {
                let loaded = page.items.len();
                state.conversations.extend(page.items);
                let rows = state
                    .conversations
                    .iter()
                    .map(|chat| SharedString::from(chat.title.as_str()))
                    .collect::<Vec<_>>();
                ui.set_contacts(ModelRc::new(VecModel::from(rows)));
                (loaded, page.count, "Нет диалогов")
            }
            ScreenData::Attachments(page) => {
                append_tracks(ui, &mut state, page.tracks);
                state.next_attachment = page.next;
                ui.set_more(state.next_attachment.is_some());
                ui.set_message(
                    if state.tracks.is_empty() && state.next_attachment.is_none() {
                        "В диалоге нет аудиовложений".into()
                    } else {
                        SharedString::default()
                    },
                );
                return;
            }
        };
        state.next_offset += loaded;
        ui.set_more(loaded > 0 && (state.next_offset as u64) < count);
        ui.set_message(if state.next_offset == 0 {
            empty_message.into()
        } else {
            SharedString::default()
        });
    }

    fn update_visible_covers(&self, visible: Range<usize>, playlists: bool) {
        let mut state = self.state.borrow_mut();
        if matches!(
            state.route,
            Route::ArtistSearch(_)
                | Route::Home
                | Route::HomeSection(..)
                | Route::SearchLanding(_)
                | Route::SuggestionSearch { .. }
        ) {
            return;
        }
        if matches!(
            state.route,
            Route::Playlists { .. } | Route::CollectionSearch(_)
        ) != playlists
        {
            return;
        }
        let limit = if playlists {
            state.playlists.len()
        } else {
            state.tracks.len()
        };
        let visible = visible.start.min(limit)..visible.end.min(limit);
        if visible == state.visible_covers {
            return;
        }
        let previous = std::mem::replace(&mut state.visible_covers, visible.clone());
        next_request(&self.grid_request);
        let Some((vk, _)) = &state.session else {
            return;
        };
        if playlists {
            self.sync_visible_covers(
                vk,
                previous,
                visible,
                192,
                AppWindow::get_playlists,
                |row| state.playlists[row].cover_url(),
                |row| &mut row.cover,
            );
        } else {
            self.sync_visible_covers(
                vk,
                previous,
                visible,
                68,
                AppWindow::get_tracks,
                |row| state.tracks[row].cover_url(false),
                |row| &mut row.cover,
            );
        }
    }

    fn open_home_entry(&self, index: usize) {
        let (destination, title, previous) = {
            let state = self.state.borrow();
            let Some(entry) = state.home_entries.get(index) else {
                return;
            };
            let Some(destination) = entry.destination.clone() else {
                return;
            };
            (
                destination,
                entry.title.clone(),
                Box::new(state.route.clone()),
            )
        };
        self.open_home_destination(destination, title, previous);
    }

    fn open_home_destination(
        &self,
        destination: HomeDestination,
        title: String,
        previous: Box<Route>,
    ) {
        let title = if title.trim().is_empty() {
            "Подборка".into()
        } else {
            title
        };
        match destination {
            HomeDestination::Library => self.open(Route::Library),
            HomeDestination::Artist(id) => self.open_collection(
                Route::Artist(Artist::from_id(id, title), previous),
                slint::Image::default(),
            ),
            HomeDestination::Playlist {
                owner,
                id,
                access_key,
            } => self.open_collection(
                Route::Playlist(
                    Playlist::from_catalog_link(owner, id, access_key, title),
                    PlaylistOrigin::Section(previous),
                ),
                slint::Image::default(),
            ),
            HomeDestination::Section(id) => {
                self.open(Route::HomeSection(HomeSection::Id(id), title, previous))
            }
            HomeDestination::CatalogUrl(url) => {
                self.open(Route::HomeSection(HomeSection::Url(url), title, previous))
            }
            HomeDestination::SearchSuggestion { query, context } => {
                self.open(Route::SuggestionSearch {
                    query,
                    context,
                    previous,
                })
            }
            HomeDestination::Browser(url) => self.open_browser(&url),
        }
    }

    fn open_concert_purchase(&self, index: usize) {
        let state = self.state.borrow();
        if let Some(url) = state
            .home_entries
            .get(index)
            .and_then(|entry| entry.concert.as_ref()?.purchase_url.as_ref())
        {
            self.open_browser(url);
        }
    }

    fn open_browser(&self, url: &reqwest::Url) {
        let Some(ui) = self.ui.upgrade() else { return };
        let result = unsafe {
            ShellExecuteW(
                crate::window_hwnd(&ui),
                w!("open"),
                &HSTRING::from(url.as_str()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            ui.set_message("Не удалось открыть ссылку".into());
        }
    }

    fn copy_product(&self, index: usize) {
        let state = self.state.borrow();
        let Some(entry) = state.home_entries.get(index) else {
            return;
        };
        let Some(HomeDestination::Browser(url)) = &entry.destination else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else { return };
        let text = format!("{}\n{}\n{url}", entry.title, entry.subtitle);
        let copied = clipboard_win::set_clipboard_string(&text).is_ok();
        ui.set_message(
            if copied {
                "Товар скопирован"
            } else {
                "Не удалось скопировать товар"
            }
            .into(),
        );
    }

    fn toggle_product_favorite(&self, index: usize) {
        let (vk, key, favorite) = {
            let mut state = self.state.borrow_mut();
            let Some((vk, profile)) = state.session.clone() else {
                return;
            };
            let Some(item) = state
                .home_entries
                .get(index)
                .and_then(|entry| entry.merch.as_ref())
            else {
                return;
            };
            let (key, favorite) = ((profile.id, item.owner, item.product), !item.favorite);
            if !state.product_updates.insert(key) {
                return;
            }
            (vk, key, favorite)
        };
        self.refresh_product(key);
        let window = self.ui.clone();
        if self
            .network
            .send(Box::new(move || {
                let result = vk.set_product_favorite(key.1, key.2, favorite);
                let _ = window.upgrade_in_event_loop(move |_| {
                    ACTIVE.with(|active| {
                        if let Some(app) = active.borrow().upgrade() {
                            app.finish_product_favorite(key, favorite, result);
                        }
                    });
                });
            }))
            .is_err()
        {
            self.finish_product_favorite(
                key,
                favorite,
                Err(anyhow::anyhow!("Очередь запросов недоступна")),
            );
        }
    }

    fn finish_product_favorite(&self, key: (i64, i64, i64), favorite: bool, result: Result<()>) {
        {
            let mut state = self.state.borrow_mut();
            state.product_updates.remove(&key);
            if state
                .session
                .as_ref()
                .is_none_or(|(_, profile)| profile.id != key.0)
            {
                return;
            }
            if result.is_ok() {
                for item in state
                    .home_entries
                    .iter_mut()
                    .filter_map(|entry| entry.merch.as_mut())
                {
                    if (item.owner, item.product) == (key.1, key.2) {
                        item.favorite = favorite;
                    }
                }
            }
        }
        self.refresh_product(key);
        if let (Err(error), Some(ui)) = (result, self.ui.upgrade()) {
            ui.set_message(format!("Не удалось изменить закладку: {error}").into());
        }
    }

    fn refresh_product(&self, key: (i64, i64, i64)) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = self.state.borrow();
        for shelf in ui
            .get_home_shelves()
            .iter()
            .filter(|shelf| matches!(shelf.kind, 14 | 15))
        {
            for (index, mut card) in shelf.cards.iter().enumerate() {
                let Some(item) = state.home_entries[card.index as usize]
                    .merch
                    .as_ref()
                    .filter(|item| (item.owner, item.product) == (key.1, key.2))
                else {
                    continue;
                };
                card.merch.favorite = item.favorite;
                card.merch.pending = state.product_updates.contains(&key);
                shelf.cards.set_row_data(index, card);
            }
        }
    }

    /// Кнопки баннера исполнителя: проигрывание, подписка и переходы.
    fn home_action(&self, shelf_index: usize, action_index: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (kind, artist_id, block_id, following, entry_index, destination) = {
            let state = self.state.borrow();
            let shelves = ui.get_home_shelves();
            let Some(row) = shelves.row_data(shelf_index) else {
                return;
            };
            let Some(card) = row.cards.row_data(0) else {
                return;
            };
            let Some(entry) = state.home_entries.get(card.index as usize) else {
                return;
            };
            let Some(button) = entry.buttons.get(action_index) else {
                return;
            };
            (
                button
                    .action
                    .as_ref()
                    .and_then(|action| action.kind.as_deref())
                    .unwrap_or_default()
                    .to_owned(),
                button.artist_id.clone(),
                button.block_id.clone(),
                button.following(),
                card.index as usize,
                button.destination().map(|destination| {
                    (destination, button.label(), Box::new(state.route.clone()))
                }),
            )
        };
        match kind.as_str() {
            "toggle_curator_subscription" => {
                self.toggle_curator_subscription(&ui, entry_index, !following);
            }
            "play_audios_from_block" | "play_shuffled_audios_from_block" => {
                let shuffled = kind == "play_shuffled_audios_from_block";
                if let Some(block_id) = block_id.filter(|id| !id.is_empty()) {
                    self.play_artist_block(&ui, block_id, shuffled);
                    return;
                }
                if self.state.borrow().tracks.is_empty() {
                    return;
                }
                if shuffled {
                    let mut state = self.state.borrow_mut();
                    state.queue.set_mode(Repeat::Shuffle);
                    let _ = session::save_playback_mode(Repeat::Shuffle.as_setting());
                    ui.set_repeat_mode(repeat_mode_ui(Repeat::Shuffle));
                    update_queue(&ui, &state.queue);
                }
                ui.invoke_play(0);
            }
            "toggle_artist_subscription" => {
                let Some(artist_id) = artist_id else { return };
                let result = {
                    let state = self.state.borrow();
                    let Some((vk, _)) = state.session.as_ref() else {
                        return;
                    };
                    if following {
                        vk.unfollow_artist(&artist_id, block_id.as_deref())
                    } else {
                        vk.follow_artist(&artist_id, block_id.as_deref())
                    }
                };
                match result {
                    Ok(()) => {
                        let labels = {
                            let mut state = self.state.borrow_mut();
                            let Some(entry) = state.home_entries.get_mut(entry_index) else {
                                return;
                            };
                            if let Some(button) = entry.buttons.get_mut(action_index) {
                                button.set_following(!following);
                            }
                            entry
                                .buttons
                                .iter()
                                .map(|button| SharedString::from(button.label()))
                                .collect::<Vec<_>>()
                        };
                        let shelves = ui.get_home_shelves();
                        for (index, mut row) in shelves.iter().enumerate() {
                            if row.kind != 10
                                || row
                                    .cards
                                    .row_data(0)
                                    .is_none_or(|card| card.index as usize != entry_index)
                            {
                                continue;
                            }
                            row.actions = ModelRc::new(VecModel::from(labels));
                            shelves.set_row_data(index, row);
                            break;
                        }
                        ui.set_message("Подписка обновлена".into());
                    }
                    Err(error) => {
                        ui.set_message(format!("Не удалось изменить подписку: {error}").into());
                    }
                }
            }
            "create_playlist" => {
                ui.set_message("Создание плейлиста доступно в разделе «Мои плейлисты»".into())
            }
            "open_section" | "open_url" => {
                if let Some((destination, title, previous)) = destination {
                    self.open_home_destination(destination, title, previous);
                }
            }
            "music_follow_owner" => {
                ui.set_message("Подписка на музыку автора ещё не перенесена".into())
            }
            _ => {}
        }
    }

    fn play_artist_block(&self, ui: &AppWindow, block_id: String, shuffled: bool) {
        let (vk, route) = {
            let mut state = self.state.borrow_mut();
            let Some((vk, _)) = state.session.clone() else {
                return;
            };
            if state.queue_loading {
                return;
            }
            state.queue_loading = true;
            (vk, state.route.clone())
        };
        next_request(&self.wave_request);
        ui.set_wave_loading(false);
        ui.set_message("Загружаем треки исполнителя…".into());
        let request = next_request(&self.queue_request);
        self.submit(
            &self.network,
            request,
            self.queue_request.clone(),
            move || {
                let page = vk.artist_track_block(&block_id)?;
                let mut catalog = CatalogPagination::default();
                catalog.advance(page.next);
                let next = (!catalog.pending.is_empty()).then_some(QueuePage {
                    route,
                    offset: 0,
                    attachment: None,
                    catalog: Some(catalog),
                });
                if page.tracks.is_empty() {
                    if let Some(next) = next {
                        let (tracks, next) = next.load_artist(
                            HashSet::new(),
                            |cursor| vk.catalog_more(cursor, CatalogView::ArtistPage),
                            |_| true,
                        )?;
                        return Ok((tracks, next, shuffled));
                    }
                }
                Ok((page.tracks, next, shuffled))
            },
            |app, ui, result| {
                let mut state = app.state.borrow_mut();
                state.queue_loading = false;
                match result {
                    Ok((tracks, next, shuffled)) if !tracks.is_empty() => {
                        state.queue_source = QueueSource::Other;
                        state.queue_failures = QueueFailures::default();
                        state.queue_page = next;
                        next_request(&app.wave_tail_request);
                        state.wave = None;
                        if shuffled {
                            state.queue.set_mode(Repeat::Shuffle);
                            let _ = session::save_playback_mode(Repeat::Shuffle.as_setting());
                            ui.set_repeat_mode(repeat_mode_ui(Repeat::Shuffle));
                        }
                        let position = state.queue.replace(tracks, 0);
                        update_queue(ui, &state.queue);
                        drop(state);
                        if let Some(position) = position {
                            app.play(position);
                        }
                    }
                    Ok(_) => ui.set_message("VK не вернул треки исполнителя".into()),
                    Err(error) => ui.set_message(
                        format!("Не удалось загрузить треки исполнителя: {error}").into(),
                    ),
                }
            },
        );
    }

    fn toggle_curator_subscription(&self, ui: &AppWindow, entry_index: usize, following: bool) {
        let (vk, account, curator_id) = {
            let mut state = self.state.borrow_mut();
            let Some((vk, profile)) = state.session.clone() else {
                return;
            };
            let curator_id = state.home_entries[entry_index].id.clone();
            if !state
                .curator_updates
                .insert((profile.id, curator_id.clone()))
            {
                return;
            }
            (vk, profile.id, curator_id)
        };
        self.refresh_curator_button(ui, &curator_id);
        let window = self.ui.clone();
        let result_id = curator_id.clone();
        if self
            .network
            .send(Box::new(move || {
                let result = vk.set_curator_following(result_id.clone(), following);
                let _ = window.upgrade_in_event_loop(move |ui| {
                    ACTIVE.with(|active| {
                        if let Some(app) = active.borrow().upgrade() {
                            app.finish_curator_subscription(
                                &ui, account, &result_id, following, result,
                            );
                        }
                    });
                });
            }))
            .is_err()
        {
            self.finish_curator_subscription(
                ui,
                account,
                &curator_id,
                following,
                Err(anyhow::anyhow!("Очередь запросов недоступна")),
            );
        }
    }

    fn finish_curator_subscription(
        &self,
        ui: &AppWindow,
        account: i64,
        curator_id: &str,
        following: bool,
        result: Result<()>,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state
                .curator_updates
                .remove(&(account, curator_id.to_owned()));
            if state
                .session
                .as_ref()
                .is_none_or(|(_, profile)| profile.id != account)
            {
                return;
            }
            if result.is_ok() {
                for entry in &mut state.home_entries {
                    if entry.kind == HomeShelfKind::CuratorBanner && entry.id == curator_id {
                        entry.buttons[0].set_following(following);
                    }
                }
            }
        }
        self.refresh_curator_button(ui, curator_id);
        if let Err(error) = result {
            ui.set_message(format!("Не удалось изменить подписку: {error}").into());
        }
    }

    fn refresh_curator_button(&self, ui: &AppWindow, curator_id: &str) {
        let state = self.state.borrow();
        let shelves = ui.get_home_shelves();
        for (index, mut shelf) in shelves.iter().enumerate() {
            if shelf.kind != 11 {
                continue;
            }
            let Some(entry) = shelf
                .cards
                .row_data(0)
                .and_then(|card| state.home_entries.get(card.index as usize))
                .filter(|entry| entry.id == curator_id)
            else {
                continue;
            };
            shelf.actions = home_banner_actions(&state, entry);
            shelves.set_row_data(index, shelf);
        }
    }

    fn select_home_banner(&self, shelf_index: usize, card_index: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        let shelves = ui.get_home_shelves();
        let Some(mut shelf) = shelves.row_data(shelf_index) else {
            return;
        };
        if shelf.kind != 4
            || shelf.selected == card_index as i32
            || card_index >= shelf.cards.row_count()
        {
            return;
        }
        if let Some(mut previous) = shelf.cards.row_data(shelf.selected as usize) {
            previous.cover = slint::Image::default();
            shelf.cards.set_row_data(shelf.selected as usize, previous);
        }
        shelf.selected = card_index as i32;
        shelves.set_row_data(shelf_index, shelf.clone());
        if let Some(card) = shelf.cards.row_data(card_index) {
            self.fetch_home_cover(&self.state.borrow(), shelf_index, card_index, &card);
        }
    }

    fn update_home_covers(&self, span: Range<usize>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        if !state
            .route
            .catalog_view()
            .is_some_and(CatalogView::has_shelves)
        {
            return;
        }
        let shelves = ui.get_home_shelves();
        let limit = shelves.row_count();
        let visible = if span.is_empty() {
            0..0
        } else {
            let first = shelves
                .iter()
                .position(|shelf| (shelf.offset + shelf.extent) as usize > span.start)
                .unwrap_or(limit);
            let end = shelves
                .iter()
                .position(|shelf| shelf.offset as usize >= span.end)
                .unwrap_or(limit);
            first..end
        };
        if visible == state.visible_covers {
            return;
        }
        let previous = std::mem::replace(&mut state.visible_covers, visible.clone());
        state.home_cover_requests.retain_visible(visible.clone());
        for shelf in previous
            .clone()
            .filter(|shelf| !visible.contains(shelf))
            .filter_map(|i| shelves.row_data(i))
        {
            for (index, mut card) in shelf.cards.iter().enumerate() {
                if card.cover.size().width != 0 {
                    card.cover = slint::Image::default();
                    shelf.cards.set_row_data(index, card);
                }
            }
        }
        for shelf_index in visible.filter(|shelf| !previous.contains(shelf)) {
            let Some(shelf) = shelves.row_data(shelf_index) else {
                continue;
            };
            for (card_index, card) in shelf.cards.iter().enumerate() {
                if card.cover.size().width == 0
                    && (shelf.kind != 4 || shelf.selected == card_index as i32)
                {
                    self.fetch_home_cover(&state, shelf_index, card_index, &card);
                }
            }
        }
    }

    fn fetch_home_cover(
        &self,
        state: &State,
        shelf_index: usize,
        card_index: usize,
        card: &HomeCard,
    ) {
        let Some((vk, _)) = &state.session else {
            return;
        };
        let Some(request) = state.home_cover_requests.shelf(shelf_index) else {
            return;
        };
        let index = card.index as usize;
        let size = match card.kind {
            0 | 3 | 5 => 68,
            4 | 10 | 11 => 900,
            12 | 13 => 128,
            16 | 17 => 200,
            21 | 22 => 320,
            _ => 192,
        };
        let url = match card.kind {
            0 | 5 => state.tracks.get(index).and_then(|row| row.cover_url(false)),
            1 => state.playlists.get(index).and_then(Playlist::cover_url),
            2 => state.artists.get(index).and_then(|row| row.cover_url(size)),
            3 | 4 | 10..=17 | 21 | 22 => state
                .home_entries
                .get(index)
                .and_then(|row| row.cover_url(size)),
            _ => None,
        };
        if let Some(url) = url {
            self.fetch_cover(vk, url.to_owned(), size, request, move |ui, cover| {
                if let Some(shelf) = ui.get_home_shelves().row_data(shelf_index) {
                    if shelf.kind != 4 || shelf.selected == card_index as i32 {
                        if let Some(mut card) = shelf.cards.row_data(card_index) {
                            card.cover = cover;
                            shelf.cards.set_row_data(card_index, card);
                        }
                    }
                }
            });
        }
    }

    fn update_artist_covers(&self, visible: Range<usize>) {
        let mut state = self.state.borrow_mut();
        if !matches!(state.route, Route::ArtistSearch(_)) {
            return;
        }
        let limit = state.artists.len();
        let visible = visible.start.min(limit)..visible.end.min(limit);
        if visible == state.visible_covers {
            return;
        }
        let previous = std::mem::replace(&mut state.visible_covers, visible.clone());
        next_request(&self.grid_request);
        if let Some((vk, _)) = &state.session {
            self.sync_visible_covers(
                vk,
                previous,
                visible,
                68,
                AppWindow::get_artists,
                |row| state.artists[row].cover_url(68),
                |row| &mut row.cover,
            );
        }
    }

    fn sync_visible_covers<'a, Row: Clone + 'static>(
        &self,
        vk: &Vk,
        previous: Range<usize>,
        visible: Range<usize>,
        size: u32,
        model: fn(&AppWindow) -> ModelRc<Row>,
        url: impl Fn(usize) -> Option<&'a str>,
        image: fn(&mut Row) -> &mut slint::Image,
    ) {
        let Some(ui) = self.ui.upgrade() else { return };
        let rows = model(&ui);
        for row in previous {
            if !visible.contains(&row) {
                if let Some(mut entry) = rows.row_data(row) {
                    if image(&mut entry).size().width > 0 {
                        *image(&mut entry) = slint::Image::default();
                        rows.set_row_data(row, entry);
                    }
                }
            }
        }
        let mut loaded = HashMap::new();
        let mut pending = HashMap::<_, Vec<_>>::new();
        for row in visible {
            if let (Some(url), Some(mut entry)) = (url(row), rows.row_data(row)) {
                let cover = image(&mut entry);
                if cover.size().width > 0 {
                    loaded.entry(url).or_insert_with(|| cover.clone());
                } else {
                    pending.entry(url).or_default().push(row);
                }
            }
        }
        let mut pending: Vec<_> = pending.into_iter().collect();
        pending.sort_unstable_by_key(|(_, indices)| indices[0]);
        for (url, indices) in pending {
            let update = move |ui: &AppWindow, cover: slint::Image| {
                let model = model(ui);
                for row in indices {
                    if let Some(mut item) = model.row_data(row) {
                        *image(&mut item) = cover.clone();
                        model.set_row_data(row, item);
                    }
                }
            };
            if let Some(cover) = loaded.get(url) {
                update(&ui, cover.clone());
            } else {
                self.fetch_cover(vk, url.to_owned(), size, &self.grid_request, update);
            }
        }
    }

    fn open_generator(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.generation.borrow().is_some() {
            return;
        }
        let state = self.state.borrow();
        let name = match &state.route {
            Route::Library => "Моя музыка",
            Route::Playlist(playlist, _) | Route::Album(playlist, _) => &playlist.title,
            _ => return,
        };
        ui.set_editor_title("Сгенерированный плейлист".into());
        ui.set_editor_description(
            format!("Плейлист, сгенерированный Snail X на основе «{name}»").into(),
        );
        ui.set_editor_hidden(true);
        ui.set_editor_message(SharedString::default());
        ui.set_generator_depth(50.0);
        ui.set_editor_mode(9);
    }

    fn generate_playlist(&self, draft: PlaylistDraft, depth: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_editor_mode() != 9 || self.generation.borrow().is_some() {
            return;
        }
        if !valid_playlist_draft(&draft) {
            ui.set_editor_message("Введите название. Максимум 1024 знака в каждом поле.".into());
            return;
        }
        let (vk, owner, source) = {
            let state = self.state.borrow();
            let Some((vk, profile)) = &state.session else {
                return;
            };
            let source = match &state.route {
                Route::Library => generate::Source::Library,
                Route::Playlist(playlist, _) | Route::Album(playlist, _) => {
                    generate::Source::Playlist(playlist.clone())
                }
                _ => return,
            };
            (vk.clone(), profile.id, source)
        };
        let generation = Arc::new(generate::Generation::default());
        self.generation.replace(Some(generation.clone()));
        ui.set_editor_busy(true);
        ui.set_generator_can_cancel(true);
        ui.set_editor_message("Готовим генерацию…".into());
        let window = self.ui.clone();
        let started = std::thread::Builder::new()
            .name("playlist-generation".into())
            .spawn(move || {
                let result = source.run(&vk, owner, draft, depth, &generation, |status| {
                    let generation = generation.clone();
                    let _ = window.upgrade_in_event_loop(move |ui| {
                        ACTIVE.with(|active| {
                            if active
                                .borrow()
                                .upgrade()
                                .is_some_and(|app| app.is_generation(&generation))
                                && !generation.cancelled()
                            {
                                ui.set_generator_can_cancel(generation.collecting());
                                ui.set_editor_message(status.into());
                            }
                        });
                    });
                });
                let _ = window.upgrade_in_event_loop(move |ui| {
                    ACTIVE.with(|active| {
                        let Some(app) = active.borrow().upgrade() else {
                            return;
                        };
                        if !app.is_generation(&generation) {
                            return;
                        }
                        app.generation.replace(None);
                        ui.set_editor_busy(false);
                        ui.set_generator_can_cancel(false);
                        if generation.cancelled() {
                            ui.set_editor_mode(0);
                            ui.set_message("Генерация плейлиста отменена".into());
                        } else {
                            match result {
                                Ok(created) => {
                                    let title = created.playlist.title.clone();
                                    app.open_collection(
                                        Route::Playlist(created.playlist, PlaylistOrigin::Mine),
                                        slint::Image::default(),
                                    );
                                    if let Some(notice) = created.notice {
                                        ui.set_editor_title(title.into());
                                        ui.set_editor_message(notice.into());
                                        ui.set_editor_mode(10);
                                    }
                                }
                                Err(error) => {
                                    ui.set_editor_message(generate::error_message(&error).into())
                                }
                            }
                        }
                    });
                });
            });
        if started.is_err() {
            self.generation.replace(None);
            ui.set_editor_busy(false);
            ui.set_generator_can_cancel(false);
            ui.set_editor_message("Не удалось запустить генерацию".into());
        }
    }

    fn is_generation(&self, generation: &Arc<generate::Generation>) -> bool {
        self.generation
            .borrow()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, generation))
    }

    fn change_playlist(&self, draft: Option<PlaylistDraft>) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_editor_busy() {
            return;
        }
        let mode = ui.get_editor_mode();
        let (vk, owner, id, audio_ids) = {
            let state = self.state.borrow();
            let Some((vk, profile)) = &state.session else {
                return;
            };
            let mut audio_ids = Vec::new();
            let id = match (&state.route, mode) {
                (_, 1) if draft.is_some() && ui.get_picker_open() && ui.get_picker_can_create() => {
                    let Some(picker) = &state.picker else { return };
                    audio_ids.clone_from(&picker.audio_ids);
                    None
                }
                (Route::Playlists { albums: false }, 1) if draft.is_some() => None,
                (Route::Playlist(playlist, _), 2 | 3)
                    if playlist.owned_by(profile.id) && (mode == 2) == draft.is_some() =>
                {
                    Some(playlist.id)
                }
                _ => return,
            };
            (vk.clone(), profile.id, id, audio_ids)
        };
        if draft
            .as_ref()
            .is_some_and(|draft| !valid_playlist_draft(draft))
        {
            ui.set_editor_message("Введите название. Максимум 1024 знака в каждом поле.".into());
            return;
        }
        ui.set_editor_busy(true);
        ui.set_editor_message(SharedString::default());
        let request = next_request(&self.request);
        self.submit(
            &self.network,
            request,
            self.request.clone(),
            move || match draft {
                Some(draft) => vk
                    .save_playlist(owner, id, draft, &audio_ids)
                    .map(|playlist| playlist.filter(|_| !audio_ids.is_empty())),
                None => vk
                    .delete_playlist(owner, id.expect("validated delete"))
                    .map(|_| None),
            },
            |app, ui, result| {
                ui.set_editor_busy(false);
                match result {
                    Ok(Some(playlist)) => app.open_collection(
                        Route::Playlist(playlist, PlaylistOrigin::Mine),
                        slint::Image::default(),
                    ),
                    Ok(None) => app.open(Route::Playlists { albums: false }),
                    Err(error) => ui.set_editor_message(error.to_string().into()),
                }
            },
        );
    }

    fn edit_library_track(&self, track: Track, toggle: bool) {
        self.edit_library_tracks(vec![track], toggle, false);
    }

    fn edit_library_tracks(&self, tracks: Vec<Track>, toggle: bool, batch: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        if tracks.is_empty() || ui.get_like_busy() || ui.get_editor_busy() {
            return;
        }
        let (vk, account, edits, already) = {
            let state = self.state.borrow();
            let Some((vk, profile)) = &state.session else {
                return;
            };
            let (edits, already) = library_edits(tracks, &state.library_marks, profile.id, toggle);
            (vk.clone(), profile.id, edits, already)
        };
        if edits.is_empty() {
            if batch {
                ui.set_message("Выбранные треки уже в «Моей музыке»".into());
            }
            return;
        }
        ui.set_like_busy(true);
        if batch {
            ui.set_message(format!("Добавляем выбранные треки · {}", edits.len()).into());
        }
        let request = next_request(&self.library_edit_request);
        let current = self.library_edit_request.clone();
        let batch_worker = batch.then(worker);
        let window = self.ui.clone();
        let total = edits.len();
        self.submit(
            batch_worker.as_ref().unwrap_or(&self.network),
            request,
            current.clone(),
            move || {
                let mut updates = Vec::new();
                let mut failed = 0;
                let mut first_error = None;
                for (index, (source, edit)) in edits.into_iter().enumerate() {
                    if index > 0 {
                        // Match the interval used by the C# library actions.
                        std::thread::sleep(Duration::from_millis(3500));
                    }
                    if current.load(Ordering::Relaxed) != request {
                        break;
                    }
                    match edit.apply(&vk, account) {
                        Ok((id, saved)) => updates.push((source, id, saved)),
                        Err(error) if !batch => return Err(error),
                        Err(error) => {
                            failed += 1;
                            first_error.get_or_insert(error);
                        }
                    }
                    if batch && index + 1 < total {
                        let current = current.clone();
                        let _ = window.upgrade_in_event_loop(move |ui| {
                            if current.load(Ordering::Relaxed) == request {
                                ui.set_message(format!(
                                    "Добавляем выбранные треки · {} из {total}", index + 1,
                                ).into());
                            }
                        });
                    }
                }
                Ok((account, updates, already, failed, first_error, batch))
            },
            |app, ui, result| {
                ui.set_like_busy(false);
                let (account, updates, already, failed, first_error, batch) = match result {
                    Ok(result) => result,
                    Err(error) => {
                        ui.set_message(error.to_string().into());
                        return;
                    }
                };
                let (library_open, stored) = if updates.is_empty() {
                    (false, true)
                } else {
                    let mut state = app.state.borrow_mut();
                    for &(source, id, saved) in &updates {
                        if saved {
                            state.library_marks.mark_saved(account, source, id);
                        } else {
                            state.library_marks.mark_deleted(id);
                        }
                    }
                    refresh_track_saves(ui, &state);
                    (
                        matches!(state.route, Route::Library),
                        state.library_marks.save(account).is_ok(),
                    )
                };
                if library_open {
                    app.open(Route::Library);
                }
                let message = if batch {
                    let mut summary = format!(
                        "Моя музыка · добавлено {}, уже были {already}, ошибок {failed}",
                        updates.len()
                    );
                    if let Some(error) = first_error {
                        summary.push_str(&format!(" · {error}"));
                    }
                    if !stored {
                        summary.push_str(" · локальные отметки не сохранились");
                    }
                    summary
                } else if !stored {
                    "VK обновил библиотеку. Локальное состояние не сохранилось.".into()
                } else if updates.first().is_some_and(|(_, _, saved)| *saved) {
                    "Трек добавлен в «Мою музыку»".into()
                } else {
                    "Трек убран из «Моей музыки»".into()
                };
                ui.set_message(message.into());
            },
        );
    }

    fn confirm_remove_selection(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_editor_busy() || ui.get_like_busy() || ui.get_editor_mode() != 0 {
            return;
        }
        let mut state = self.state.borrow_mut();
        let Some((_, profile)) = &state.session else {
            return;
        };
        let Some(target) = RemovalTarget::from_route(&state.route, profile.id) else {
            return;
        };
        let mut seen = HashSet::new();
        let tracks: Vec<_> = state
            .track_selection
            .tracks(&state.tracks)
            .filter(|track| target.allows(track) && seen.insert((track.owner_id, track.id)))
            .cloned()
            .collect();
        if tracks.is_empty() {
            return;
        }
        let label = format!("«{}» · выбрано треков — {}", target.name(), tracks.len());
        state.pending_delete = tracks;
        drop(state);
        ui.set_editor_title(label.into());
        ui.set_editor_message(SharedString::default());
        ui.set_editor_mode(target.editor_mode());
    }

    fn remove_selected_tracks(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_editor_busy() || ui.get_like_busy() || !matches!(ui.get_editor_mode(), 6 | 8) {
            return;
        }
        let (vk, target, tracks) = {
            let state = self.state.borrow();
            let Some((vk, profile)) = &state.session else {
                return;
            };
            let Some(target) = RemovalTarget::from_route(&state.route, profile.id) else {
                return;
            };
            if target.editor_mode() != ui.get_editor_mode()
                || state.pending_delete.is_empty()
                || state
                    .pending_delete
                    .iter()
                    .any(|track| !target.allows(track))
            {
                return;
            }
            (vk.clone(), target, state.pending_delete.clone())
        };
        ui.set_editor_busy(true);
        ui.set_editor_message("Удаляем выбранные треки…".into());
        let request = next_request(&self.request);
        let current = self.request.clone();
        let window = self.ui.clone();
        let total = tracks.len();
        self.submit(
            &worker(),
            request,
            current.clone(),
            move || {
                let mut removed = HashSet::new();
                let mut first_error = None;
                for (index, track) in tracks.into_iter().enumerate() {
                    if index > 0 {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    if current.load(Ordering::Relaxed) != request {
                        break;
                    }
                    match target.remove(&vk, &track) {
                        Ok(()) => {
                            removed.insert((track.owner_id, track.id));
                        }
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                    if index + 1 < total {
                        let current = current.clone();
                        let _ = window.upgrade_in_event_loop(move |ui| {
                            if current.load(Ordering::Relaxed) == request {
                                ui.set_editor_message(
                                    format!("Проверено {} из {total}", index + 1).into(),
                                );
                            }
                        });
                    }
                }
                if removed.is_empty() {
                    return Err(
                        first_error.unwrap_or_else(|| anyhow::anyhow!("VK не подтвердил удаление"))
                    );
                }
                Ok((target, removed, total, first_error))
            },
            |app, ui, result| {
                ui.set_editor_busy(false);
                match result {
                    Ok((target, removed, total, first_error)) => {
                        let stored = if let RemovalTarget::Library(owner) = &target {
                            let mut state = app.state.borrow_mut();
                            for &(_, id) in &removed {
                                state.library_marks.mark_deleted(id);
                            }
                            refresh_track_saves(ui, &state);
                            state.library_marks.save(*owner).is_ok()
                        } else {
                            true
                        };
                        let resume = app.reconcile_queue(ui, target.queue_source(), |queue| {
                            queue.remove_matching(|track| {
                                removed.contains(&(track.owner_id, track.id))
                            })
                        });
                        ui.set_editor_title(
                            format!(
                                "Из «{}» удалено {} из {total}",
                                target.name(),
                                removed.len()
                            )
                            .into(),
                        );
                        let mut detail =
                            first_error.map_or_else(String::new, |error| error.to_string());
                        if !stored {
                            if !detail.is_empty() {
                                detail.push('\n');
                            }
                            detail.push_str("Не удалось сохранить отметки для восстановления.");
                        }
                        ui.set_editor_message(detail.into());
                        ui.set_editor_mode(7);
                        if resume {
                            app.advance_queue(false);
                        }
                    }
                    Err(error) => ui.set_editor_message(error.to_string().into()),
                }
            },
        );
    }

    fn reconcile_queue(
        &self,
        ui: &AppWindow,
        source: QueueSource,
        remove: impl FnOnce(&mut Queue) -> usize,
    ) -> bool {
        let mut state = self.state.borrow_mut();
        if state.queue_source != source {
            return false;
        }
        let removed = remove(&mut state.queue);
        if let Some(page) = &mut state.queue_page {
            page.offset = page.offset.saturating_sub(removed);
        }
        if state.queue_loading {
            next_request(&self.queue_request);
        }
        update_queue(ui, &state.queue);
        std::mem::take(&mut state.queue_loading)
    }

    fn remove_track(&self, track: Track) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_busy() || ui.get_editor_busy() || ui.get_like_busy() {
            return;
        }
        let (vk, route) = {
            let state = self.state.borrow();
            let Some((vk, profile)) = &state.session else {
                return;
            };
            match (&state.route, ui.get_editor_mode()) {
                (Route::Library, 4) if track.owner_id == profile.id => {}
                (Route::Playlist(playlist, _), 5) if playlist.editable_by(profile.id) => {}
                _ => {
                    ui.set_editor_message("Нет прав на удаление этого трека".into());
                    return;
                }
            }
            (vk.clone(), state.route.clone())
        };
        ui.set_editor_busy(true);
        ui.set_editor_message(SharedString::default());
        let request = next_request(&self.request);
        self.submit(
            &self.network,
            request,
            self.request.clone(),
            move || {
                if let Route::Playlist(playlist, _) = &route {
                    vk.remove_from_playlist(playlist, &track)?;
                } else {
                    vk.delete_track(&track)?;
                }
                Ok((route, track))
            },
            |app, ui, result| match result {
                Ok((route, track)) => {
                    if let Route::Playlist(playlist, _) = &route {
                        let resume = app.reconcile_queue(
                            ui,
                            QueueSource::Playlist(playlist.owner_id, playlist.id),
                            |queue| queue.remove(&track),
                        );
                        app.open_collection(route, ui.get_playlist_cover());
                        if resume {
                            app.advance_queue(false);
                        }
                    } else {
                        let mut state = app.state.borrow_mut();
                        state.library_marks.mark_deleted(track.id);
                        if let Some((_, profile)) = &state.session {
                            let _ = state.library_marks.save(profile.id);
                        }
                        refresh_track_saves(ui, &state);
                        drop(state);
                        app.open(route);
                    }
                }
                Err(error) => {
                    ui.set_editor_busy(false);
                    ui.set_editor_message(error.to_string().into());
                }
            },
        );
    }

    fn close_wave_settings(&self, ui: &AppWindow) {
        next_request(&self.wave_settings_request);
        self.state.borrow_mut().wave_choices.clear();
        ui.set_wave_settings_open(false);
        ui.set_wave_choices(ModelRc::default());
    }

    fn open_wave_settings(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some((vk, _)) = self.state.borrow().session.clone() else {
            return;
        };
        ui.set_wave_settings_open(true);
        ui.set_wave_settings_title("Настроить VK Микс".into());
        ui.set_wave_settings_subtitle(SharedString::default());
        ui.set_wave_settings_status("Загружаем настройки…".into());
        let request = next_request(&self.wave_settings_request);
        self.submit(
            &self.network,
            request,
            self.wave_settings_request.clone(),
            move || vk.mix_settings(),
            |app, ui, result| match result {
                Ok(settings) => {
                    let mut state = app.state.borrow_mut();
                    let mut rows = Vec::new();
                    for category in settings.mix_categories {
                        for (index, option) in category.options.into_iter().enumerate() {
                            let selected = if state.wave_options.is_empty() {
                                option.selected
                            } else {
                                state
                                    .wave_options
                                    .get(&category.id)
                                    .is_some_and(|ids| ids.contains(&option.id))
                            };
                            rows.push(MixChoice {
                                category: if index == 0 {
                                    category.title.as_str().into()
                                } else {
                                    SharedString::default()
                                },
                                title: option.title.as_str().into(),
                                selected,
                            });
                            state.wave_choices.push((category.id.clone(), option.id));
                        }
                    }
                    ui.set_wave_settings_title(
                        settings
                            .title
                            .unwrap_or_else(|| "Настроить VK Микс".into())
                            .into(),
                    );
                    ui.set_wave_settings_subtitle(settings.subtitle.unwrap_or_default().into());
                    ui.set_wave_settings_status(if rows.is_empty() {
                        "VK не вернул настройки".into()
                    } else {
                        SharedString::default()
                    });
                    ui.set_wave_choices(ModelRc::new(VecModel::from(rows)));
                }
                Err(error) => ui.set_wave_settings_status(error.to_string().into()),
            },
        );
    }

    fn apply_wave_settings(&self, reset: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut options = MixOptions::new();
        if !reset {
            let state = self.state.borrow();
            for (row, (category, option)) in ui.get_wave_choices().iter().zip(&state.wave_choices) {
                if row.selected {
                    options
                        .entry(category.clone())
                        .or_default()
                        .push(option.clone());
                }
            }
        }
        self.state.borrow_mut().wave_options = options;
        self.close_wave_settings(&ui);
        next_request(&self.wave_request);
        ui.set_wave_loading(false);
        self.start_wave(false);
    }

    fn start_wave(&self, own_music: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_wave_loading() {
            return;
        }
        let Some((vk, _)) = self.state.borrow().session.clone() else {
            return;
        };
        let options = if own_music {
            MixOptions::new()
        } else {
            self.state.borrow().wave_options.clone()
        };
        next_request(&self.wave_tail_request);
        let skipped = {
            let mut state = self.state.borrow_mut();
            if let Some(wave) = state.wave.as_mut() {
                wave.loading = false;
            }
            state.skipped_performers.clone()
        };
        ui.set_wave_loading(true);
        let request = next_request(&self.wave_request);
        let current = self.wave_request.clone();
        self.submit(
            &self.wave_network,
            request,
            current.clone(),
            move || {
                let tracks = crate::wave::load(
                    false,
                    own_music,
                    &crate::wave::Recent::default(),
                    |track| !skipped.contains(&track.artist),
                    |append| fetch_wave(&vk, own_music, append, &options, request, &current),
                )?;
                Ok((own_music, options, tracks))
            },
            |app, ui, result| {
                ui.set_wave_loading(false);
                match result {
                    Ok((own_music, options, tracks)) if !tracks.is_empty() => {
                        let mut state = app.state.borrow_mut();
                        next_request(&app.queue_request);
                        state.queue_loading = false;
                        state.queue_source = QueueSource::Other;
                        state.queue_failures = QueueFailures::default();
                        state.queue_page = None;
                        state.wave = Some(WaveContinuation {
                            own_music,
                            options,
                            loading: false,
                            waiting: false,
                            retries: 0,
                        });
                        let first = state.queue.replace(tracks, 0);
                        update_queue(ui, &state.queue);
                        drop(state);
                        if let Some(index) = first {
                            app.play(index);
                        }
                    }
                    Ok(_) => ui.set_message("VK не вернул треки для «Моей волны»".into()),
                    Err(error) => {
                        ui.set_message(format!("Не удалось запустить «Мою волну»: {error}").into())
                    }
                }
            },
        );
    }

    fn load_wave_tail(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.get_wave_loading() {
            return;
        }
        let (vk, own_music, options, recent, skipped, unavailable) = {
            let mut state = self.state.borrow_mut();
            let Some((vk, _)) = state.session.clone() else {
                return;
            };
            let Some(wave) = state.wave.as_mut() else {
                return;
            };
            if wave.loading {
                return;
            }
            wave.loading = true;
            (
                vk,
                wave.own_music,
                wave.options.clone(),
                crate::wave::Recent::from_queue(state.queue.entries().rev()),
                state.skipped_performers.clone(),
                state.queue_failures.unavailable.clone(),
            )
        };
        let request = next_request(&self.wave_tail_request);
        let current = self.wave_tail_request.clone();
        self.submit(
            &self.wave_network,
            request,
            current.clone(),
            move || {
                let mut attempts = 0;
                crate::wave::load(
                    true,
                    own_music,
                    &recent,
                    |track| {
                        !skipped.contains(&track.artist)
                            && !unavailable.contains(&(track.owner_id, track.id))
                    },
                    |append| {
                        if attempts > 0 {
                            std::thread::sleep(Duration::from_millis(350));
                        }
                        attempts += 1;
                        fetch_wave(&vk, own_music, append, &options, request, &current)
                    },
                )
            },
            |app, ui, result| app.finish_wave_tail(ui, result),
        );
    }

    fn finish_wave_tail(&self, ui: &AppWindow, result: Result<Vec<Track>>) {
        let mut state = self.state.borrow_mut();
        let Some(wave) = state.wave.as_mut() else {
            return;
        };
        wave.loading = false;
        let failure = match result {
            Ok(tracks) if !tracks.is_empty() => {
                let waiting = wave.waiting;
                wave.retries = 0;
                let first_row = ui.get_queue_rows().row_count();
                state.queue.append(tracks);
                append_queue(ui, &state.queue, first_row);
                drop(state);
                if waiting {
                    self.advance_queue(false);
                }
                return;
            }
            Ok(_) => None,
            Err(error) => Some(error),
        };
        if !wave.waiting {
            return;
        }
        let delays = [Duration::from_secs(2), Duration::from_secs(5)];
        if let Some(&delay) = delays.get(wave.retries) {
            wave.retries += 1;
            ui.set_message("Ждём продолжение «Моей волны»…".into());
            let app = self.weak_self.clone();
            let request = self.wave_tail_request.load(Ordering::Relaxed);
            Timer::single_shot(delay, move || {
                if let Some(app) = app.upgrade() {
                    let waiting = app
                        .state
                        .borrow()
                        .wave
                        .as_ref()
                        .is_some_and(|wave| wave.waiting);
                    if waiting && app.wave_tail_request.load(Ordering::Relaxed) == request {
                        app.load_wave_tail();
                    }
                }
            });
        } else {
            ui.set_message(match failure {
                None => {
                    "VK пока не вернул новых треков. Нажмите «Далее», чтобы продолжить волну".into()
                }
                Some(error) => format!(
                    "Не удалось продолжить «Мою волну». Нажмите «Далее», чтобы повторить: {error}"
                )
                .into(),
            });
        }
    }

    fn play_row(&self, index: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        let position = {
            let mut state = self.state.borrow_mut();
            if index >= state.tracks.len() {
                return;
            }
            if ui.get_wave_loading() {
                next_request(&self.wave_request);
                ui.set_wave_loading(false);
            }
            let tracks = state.tracks.clone();
            next_request(&self.wave_tail_request);
            state.wave = None;
            state.queue_source = QueueSource::from_route(&state.route);
            state.queue_failures = QueueFailures::default();
            state.queue_page = ui.get_more().then(|| QueuePage {
                route: state.route.clone(),
                offset: state.next_offset,
                attachment: state.next_attachment.clone(),
                catalog: state
                    .route
                    .catalog_view()
                    .is_some_and(|view| {
                        view.has_shelves() || matches!(view, CatalogView::ArtistTracks)
                    })
                    .then(|| state.catalog.clone()),
            });
            let position = state.queue.replace(tracks, index);
            update_queue(&ui, &state.queue);
            position
        };
        if let Some(position) = position {
            self.play(position);
        }
    }

    fn advance_queue(&self, automatic: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        if state.queue_loading {
            return;
        }
        let next = state.queue.next_matching(automatic, false, |track| {
            !state.skipped_performers.contains(&track.artist) && state.queue_failures.allows(track)
        });
        if let Some(wave) = state.wave.as_mut() {
            if let Some(index) = next {
                drop(state);
                self.play(index);
            } else {
                wave.waiting = true;
                drop(state);
                ui.set_message("Загружаем продолжение «Моей волны»…".into());
                self.load_wave_tail();
            }
            return;
        }
        if next.is_some() || state.queue_page.is_none() {
            let next = next.or_else(|| {
                state.queue.next_matching(automatic, true, |track| {
                    !state.skipped_performers.contains(&track.artist)
                        && state.queue_failures.allows(track)
                })
            });
            let filtered = next.is_none() && state.queue.entries().next().is_some();
            let unavailable = !state.queue_failures.unavailable.is_empty();
            drop(state);
            if let Some(index) = next {
                self.play(index);
            } else if unavailable {
                ui.set_message("В очереди нет доступных треков".into());
            } else if filtered {
                ui.set_message("В очереди остались только пропускаемые исполнители".into());
            }
            return;
        }
        let (Some(page), Some((vk, profile))) = (state.queue_page.clone(), state.session.clone())
        else {
            return;
        };
        let known_tracks = if page.catalog.is_some() {
            state
                .queue
                .entries()
                .map(|track| (track.owner_id, track.id))
                .collect()
        } else {
            HashSet::new()
        };
        let skipped = state.skipped_performers.clone();
        let unavailable = state.queue_failures.unavailable.clone();
        state.queue_loading = true;
        drop(state);
        ui.set_message("Загружаем следующие треки…".into());
        let request = next_request(&self.queue_request);
        self.submit(
            &self.network,
            request,
            self.queue_request.clone(),
            move || {
                let can_play = |track: &Track| {
                    !skipped.contains(&track.artist)
                        && !unavailable.contains(&(track.owner_id, track.id))
                };
                if let Some(view) = page.route.catalog_view().filter(|_| page.catalog.is_some()) {
                    return page.load_artist(known_tracks, |cursor| vk.catalog_more(cursor, view), can_play);
                }
                let mut next = Some(page);
                let mut tracks = Vec::new();
                for _ in 0..5 {
                    let Some(page) = next.take() else { break };
                    let (batch, following) = page.load(|route, offset, cursor| {
                        route.load(&vk, profile.id, offset, cursor)
                    })?;
                    let ready = batch.iter().any(can_play);
                    tracks.extend(batch);
                    next = following;
                    if ready {
                        break;
                    }
                }
                Ok((tracks, next))
            },
            |app, ui, result| {
                let mut state = app.state.borrow_mut();
                state.queue_loading = false;
                match result {
                    Ok((tracks, next_page)) => {
                        let first_row = ui.get_queue_rows().row_count();
                        let more = next_page.is_some();
                        state.queue_page = next_page;
                        state.queue.append(tracks);
                        append_queue(ui, &state.queue, first_row);
                        let index =
                            state
                                .queue
                                .next_matching(false, state.queue_page.is_none(), |track| {
                                    !state.skipped_performers.contains(&track.artist)
                                        && state.queue_failures.allows(track)
                                });
                        let filtered = index.is_none()
                            && state
                                .queue
                                .entries()
                                .any(|track| state.skipped_performers.contains(&track.artist));
                        let unavailable = !state.queue_failures.unavailable.is_empty();
                        drop(state);
                        if let Some(index) = index {
                            app.play(index);
                        } else if more {
                            ui.set_message("Подходящих треков пока нет. Нажмите «Далее», чтобы продолжить поиск".into());
                        } else if unavailable {
                            ui.set_message("Среди следующих треков нет доступных записей".into());
                        } else if filtered {
                            ui.set_message(
                                "Среди следующих треков пока только пропускаемые исполнители"
                                    .into(),
                            );
                        } else {
                            ui.set_message("На следующих страницах нет треков".into());
                        }
                    }
                    Err(error) => {
                        ui.set_message(
                            format!("Не удалось загрузить следующие треки: {error}").into(),
                        );
                    }
                }
            },
        );
    }

    fn play(&self, index: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (vk, track, prefetch) = {
            let mut state = self.state.borrow_mut();
            let Some((vk, _)) = state.session.clone() else {
                return;
            };
            let Some(track) = state.queue.select(index) else {
                return;
            };
            if state.queue_loading {
                next_request(&self.queue_request);
                state.queue_loading = false;
            }
            if state.skipped_performers.contains(&track.artist) {
                next_request(&self.audio_request);
                state.downloading = false;
                drop(state);
                self.advance_queue(false);
                return;
            }
            state.downloading = true;
            ui.set_queue_current(index as i32);
            if let Some(wave) = state.wave.as_mut() {
                wave.waiting = false;
                wave.retries = 0;
            }
            let prefetch = state.wave.is_some()
                && state
                    .queue
                    .entries()
                    .skip(index + 1)
                    .filter(|track| {
                        !state.skipped_performers.contains(&track.artist)
                            && state.queue_failures.allows(track)
                    })
                    .take(5)
                    .count()
                    < 5;
            (vk, track, prefetch)
        };
        self.request_audio(vk, track, false);
        if prefetch {
            self.load_wave_tail();
        }
    }

    fn request_audio(&self, vk: Vk, mut track: Track, refresh: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        if refresh {
            track.url.clear();
        }
        let request = next_request(&self.audio_request);
        next_request(&self.lyrics_request);
        ui.set_message(
            if refresh {
                format!("Обновляем ссылку для «{}»…", track.title)
            } else {
                format!("Загрузка «{}»…", track.title)
            }
            .into(),
        );
        self.submit(
            &self.media,
            request,
            self.audio_request.clone(),
            move || {
                let url = vk.audio_url(&track)?;
                Ok((track, url, refresh))
            },
            |app, ui, result| app.start_audio(ui, result),
        );
    }

    fn start_audio(&self, ui: &AppWindow, result: Result<(Track, reqwest::Url, bool)>) {
        let mut state = self.state.borrow_mut();
        state.downloading = false;
        let window = self.ui.clone();
        let generation = self.media_controls.clone();
        let request = generation.load(Ordering::Relaxed).wrapping_add(1);
        let dispatch = move |action| {
            let generation = generation.clone();
            let _ = window.upgrade_in_event_loop(move |ui| {
                if generation.load(Ordering::Relaxed) != request {
                    return;
                }
                match action {
                    MediaAction::Next => ui.invoke_next(),
                    MediaAction::Previous => ui.invoke_previous(),
                    MediaAction::Play if !ui.get_playing() => ui.invoke_pause(),
                    MediaAction::Pause if ui.get_playing() => ui.invoke_pause(),
                    _ => {}
                }
            });
        };
        match result.and_then(|(mut track, url, refreshed)| {
            state.audio.play(
                url.as_str(),
                ui.get_volume(),
                &track.title,
                &track.artist,
                dispatch,
            )?;
            track.url = url.into();
            Ok((track, refreshed))
        }) {
            Ok((track, refreshed)) => {
                if refreshed {
                    state.queue.remember_stream(&track);
                    for row in &mut state.tracks {
                        if (row.owner_id, row.id) == (track.owner_id, track.id) {
                            row.url.clone_from(&track.url);
                        }
                    }
                }
                state
                    .queue_failures
                    .unavailable
                    .remove(&(track.owner_id, track.id));
                self.media_controls.store(request, Ordering::Relaxed);
                ui.set_now_title(track.title.as_str().into());
                ui.set_now_artist(track.artist.as_str().into());
                ui.set_now_cover(slint::Image::default());
                ui.set_now_has_album(
                    track
                        .album
                        .as_ref()
                        .is_some_and(|album| album.id.is_some() && album.owner_id.is_some()),
                );
                ui.set_now_has_artists(
                    track.artists().next().is_some() || !track.artist.trim().is_empty(),
                );
                ui.set_playing(true);
                ui.set_progress(0.0);
                ui.set_track_time("0:00".into());
                ui.set_track_length(duration_text(track.duration).into());
                ui.set_message(SharedString::default());
                if let (Some((vk, _)), Some(url)) = (&state.session, track.cover_url(true)) {
                    let size = if ui.get_fullscreen_player() { 440 } else { 128 };
                    self.fetch_cover(
                        vk,
                        url.to_owned(),
                        size,
                        &self.audio_request,
                        |ui, cover| {
                            ui.set_now_cover(cover);
                        },
                    );
                }
                state.current = Some(track);
                state.stream_attempt = StreamAttempt {
                    refreshed,
                    started: false,
                };
                state.position_sync = PositionClock::default();
                refresh_now_reactions(ui, &state);
                state.lyrics.clear();
                ui.set_lyrics_rows(ModelRc::default());
                ui.set_lyrics_words(ModelRc::default());
                ui.set_lyrics_active(-1);
                ui.set_lyrics_fill(0.0);
                ui.set_lyrics_provider(SharedString::default());
                ui.set_lyrics_timed(false);
                set_active_row(ui, &state);
                drop(state);
                self.broadcast_current();
                if ui.get_lyrics_open() {
                    self.load_lyrics();
                }
                self.watch_progress();
            }
            Err(error) => {
                if let Some(unavailable) = error.downcast_ref::<crate::vk::UnavailableAudio>() {
                    if state.queue_failures.skip(unavailable.key) {
                        drop(state);
                        self.advance_queue(false);
                        return;
                    }
                    ui.set_message(
                        "Несколько треков подряд недоступны. Выбери другой трек или нажми «Далее»."
                            .into(),
                    );
                } else {
                    ui.set_message(error.to_string().into());
                }
            }
        }
    }

    fn toggle_broadcast(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        let Some((_, profile)) = &state.session else {
            return;
        };
        let enabled = !state.broadcast;
        let saved = session::save_broadcast(profile.id, enabled);
        if enabled {
            if let Err(error) = saved {
                ui.set_message(format!("Не удалось включить трансляцию: {error}").into());
                return;
            }
        } else if let Err(error) = saved {
            ui.set_message(
                format!(
                    "Трансляция выключена до перезапуска. Не удалось сохранить настройку: {error}"
                )
                .into(),
            );
        } else {
            ui.set_message("Трансляция в статус VK выключена".into());
        }
        state.broadcast = enabled;
        drop(state);
        ui.set_broadcast_active(enabled);
        if enabled {
            ui.set_message("Трансляция в статус VK включена".into());
            self.broadcast_current();
        } else {
            next_request(&self.broadcast_request);
        }
    }

    fn broadcast_current(&self) {
        let state = self.state.borrow();
        if !state.broadcast {
            return;
        }
        let (Some((vk, _)), Some(track)) = (&state.session, &state.current) else {
            return;
        };
        let (vk, track) = (vk.clone(), track.clone());
        let request = next_request(&self.broadcast_request);
        self.submit(
            &self.network,
            request,
            self.broadcast_request.clone(),
            move || vk.broadcast_track(&track),
            |_, ui, result| {
                if let Err(error) = result {
                    ui.set_message(format!("Не удалось обновить статус VK: {error}").into());
                }
            },
        );
    }

    fn load_lyrics(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let (vk, track) = {
            let state = self.state.borrow();
            let (Some((vk, _)), Some(track)) = (&state.session, &state.current) else {
                ui.set_lyrics_message("Выберите трек".into());
                return;
            };
            (vk.clone(), track.clone())
        };
        let request = next_request(&self.lyrics_request);
        let source = ui.get_lyrics_source();
        ui.set_lyrics_message("Загружаем текст…".into());
        ui.set_lyrics_provider(SharedString::default());
        self.submit(
            &self.network,
            request,
            self.lyrics_request.clone(),
            move || vk.lyrics(&track, source),
            |app, ui, result| match result {
                Ok(lyrics) => {
                    ui.set_lyrics_message(if lyrics.text.is_empty() {
                        "У трека нет текста".into()
                    } else {
                        SharedString::default()
                    });
                    let text = lyrics.text;
                    let rows = text
                        .iter()
                        .map(|line| SharedString::from(line.as_str()))
                        .collect::<Vec<_>>();
                    ui.set_lyrics_rows(ModelRc::new(VecModel::from(rows)));
                    ui.set_lyrics_provider(lyrics.source.into());
                    let mut state = app.state.borrow_mut();
                    state.lyrics = lyrics.timed;
                    ui.set_lyrics_timed(!state.lyrics.is_empty());
                    let position = state.smoothed_position();
                    set_lyric_position(ui, &state.lyrics, position);
                    drop(state);
                    if ui.get_playing() {
                        app.watch_progress();
                    }
                    if app.state.borrow().align_lyrics {
                        if let Some(track) = app.state.borrow().current.clone() {
                            if app.state.borrow().lyrics.is_empty() {
                                // Раскладка текста без таймингов — экспериментальная.
                                if app.state.borrow().align_generate {
                                    app.spawn_generated_sync(track, text);
                                }
                            } else {
                                app.spawn_alignment(track);
                            }
                        }
                    }
                }
                Err(error) => ui.set_lyrics_message(error.to_string().into()),
            },
        );
    }

    /// Выравнивает строки текущего трека по громкости звука в фоне.
    fn spawn_alignment(&self, track: Track) {
        let lyrics = self.state.borrow().lyrics.clone();
        if lyrics.iter().all(|line| line.exact_words) || track.url.is_empty() {
            return;
        }
        let request = self.lyrics_request.load(Ordering::Relaxed);
        let current = self.lyrics_request.clone();
        let ui = self.ui.clone();
        let _ = self.align.send(Box::new(move || {
            if current.load(Ordering::Relaxed) != request {
                return;
            }
            let Some(analysis) = track_analysis(&track) else {
                return;
            };
            let mut aligned = lyrics;
            crate::align::apply(&mut aligned, &analysis);
            let _ = ui.upgrade_in_event_loop(move |ui| {
                if current.load(Ordering::Relaxed) != request {
                    return;
                }
                ACTIVE.with(|active| {
                    if let Some(app) = active.borrow().upgrade() {
                        let mut state = app.state.borrow_mut();
                        let position = state.smoothed_position();
                        state.lyrics = aligned;
                        set_lyric_position(&ui, &state.lyrics, position);
                    }
                });
            });
        }));
    }

    /// Собирает тайминги для текста без синхронизации: строки раскладываются
    /// по звучащим участкам трека. Результат кэшируется вместе с разбором звука.
    fn spawn_generated_sync(&self, track: Track, text: Vec<String>) {
        if text.is_empty() || track.url.is_empty() {
            return;
        }
        let duration = u64::from(track.duration) * 1000;
        let request = self.lyrics_request.load(Ordering::Relaxed);
        let current = self.lyrics_request.clone();
        let ui = self.ui.clone();
        let _ = self.align.send(Box::new(move || {
            if current.load(Ordering::Relaxed) != request {
                return;
            }
            let Some(analysis) = track_analysis(&track) else {
                return;
            };
            let generated = crate::align::generate(&text, &analysis, duration);
            if generated.is_empty() {
                return;
            }
            let _ = ui.upgrade_in_event_loop(move |ui| {
                if current.load(Ordering::Relaxed) != request {
                    return;
                }
                ACTIVE.with(|active| {
                    if let Some(app) = active.borrow().upgrade() {
                        let mut state = app.state.borrow_mut();
                        if !state.lyrics.is_empty() {
                            return;
                        }
                        state.lyrics = generated;
                        ui.set_lyrics_timed(true);
                        let position = state.smoothed_position();
                        set_lyric_position(&ui, &state.lyrics, position);
                        drop(state);
                        if ui.get_playing() {
                            app.watch_progress();
                        }
                    }
                });
            });
        }));
    }

    fn toggle_pause(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        if state.current.is_none() {
            if state.wave.is_some() && !state.downloading {
                drop(state);
                self.advance_queue(false);
                return;
            }
            let start = !state.downloading && !state.queue_loading && !state.tracks.is_empty();
            drop(state);
            if start {
                self.play_row(0);
            }
            return;
        }
        let playing = match state.audio.toggle_pause() {
            Ok(playing) => playing,
            Err(error) => {
                ui.set_message(error.to_string().into());
                return;
            }
        };
        ui.set_playing(playing);
        state.position_sync.sample = None;
        if playing {
            self.watch_progress();
        } else {
            if let Some(wave) = state.wave.as_mut() {
                wave.waiting = false;
            }
            self.timer.stop();
        }
    }

    fn seek(&self, value: f32) {
        let mut state = self.state.borrow_mut();
        if let Some(track) = &state.current {
            let seconds = f64::from(value.clamp(0.0, 1.0)) * f64::from(track.duration);
            let position = Duration::from_secs_f64(seconds);
            if let Err(error) = state.audio.seek(position) {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_message(error.to_string().into());
                }
            } else {
                state.position_sync.seek(position, Instant::now());
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_progress(value.clamp(0.0, 1.0));
                    ui.set_track_time(duration_text(seconds as u32).into());
                    set_lyric_position(&ui, &state.lyrics, position);
                }
            }
        }
    }

    fn watch_progress(&self) {
        let weak = self.weak_self.clone();
        let interval = if self
            .ui
            .upgrade()
            .is_some_and(|ui| ui.get_lyrics_open() && ui.get_lyrics_timed())
        {
            40
        } else {
            250
        };
        self.timer.start(
            TimerMode::Repeated,
            Duration::from_millis(interval),
            move || {
                if let Some(app) = weak.upgrade() {
                    app.tick();
                }
            },
        );
    }

    fn tick(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        let status = state.audio.status();
        if status != Status::Active {
            let failure = state.audio.failure();
            state.audio.stop();
            next_request(&self.media_controls);
            let stopped_track = state.current.take();
            ui.set_now_liked(false);
            ui.set_now_disliked(false);
            ui.set_now_skip_artist(false);
            ui.set_now_has_album(false);
            ui.set_now_has_artists(false);
            self.timer.stop();
            ui.set_playing(false);
            ui.set_progress(if status == Status::Finished { 1.0 } else { 0.0 });
            ui.set_track_time(if status == Status::Finished {
                ui.get_track_length()
            } else {
                "0:00".into()
            });
            set_active_row(&ui, &state);
            if status == Status::Failed {
                if state.downloading || state.queue_loading {
                    return;
                }
                if let Some(track) = stopped_track {
                    match state.stream_attempt.on_failure(failure) {
                        StreamRecovery::Refresh => {
                            if let Some((vk, _)) = state.session.clone() {
                                state.downloading = true;
                                drop(state);
                                self.request_audio(vk, track, true);
                                return;
                            }
                        }
                        StreamRecovery::Skip => {
                            if state.queue_failures.skip((track.owner_id, track.id)) {
                                drop(state);
                                self.advance_queue(false);
                                return;
                            }
                        }
                        StreamRecovery::Report => {}
                    }
                }
                ui.set_message(failure.map_or_else(
                    || "Windows не смогла воспроизвести этот поток".into(),
                    |code| {
                        format!("Windows не смогла воспроизвести этот поток (0x{code:08X})").into()
                    },
                ));
                return;
            }
            state.queue_failures.consecutive = 0;
            let advance = !state.downloading && status == Status::Finished;
            drop(state);
            if advance {
                self.advance_queue(true);
            }
        } else if let Some(track) = state.current.clone() {
            let position = state.smoothed_position();
            if track.duration > 0 {
                ui.set_progress((position.as_secs_f32() / track.duration as f32).clamp(0.0, 1.0));
            }
            let time = duration_text(position.as_secs() as u32);
            if ui.get_track_time().as_str() != time {
                ui.set_track_time(time.into());
            }
            if ui.get_lyrics_open() {
                set_lyric_position(&ui, &state.lyrics, position);
            }
        }
    }

    fn toggle_track_selection(&self, index: usize, extend: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        if index >= state.tracks.len() {
            return;
        }
        let (range, selected) = state.track_selection.toggle(index, extend);
        set_selected_rows(&ui, range, selected);
        ui.set_selected_track_count(state.track_selection.rows.len() as i32);
    }

    fn clear_track_selection(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let previous = std::mem::take(&mut self.state.borrow_mut().track_selection);
        set_selected_rows(&ui, previous.rows, false);
        ui.set_selected_track_count(0);
        ui.set_track_pick_mode(false);
    }

    fn download_track(&self, index: i32, reuse_folder: bool) {
        let track = {
            let state = self.state.borrow();
            if index < 0 {
                state.current.clone()
            } else {
                state.tracks.get(index as usize).cloned()
            }
        };
        if let Some(track) = track {
            self.start_download(download::Source::Track(track), reuse_folder);
        }
    }

    fn start_download(&self, source: download::Source, reuse_folder: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.downloads.borrow().pending.len() >= DOWNLOAD_QUEUE_LIMIT {
            ui.set_message(
                "В очереди уже 32 задачи. Освободите место, чтобы добавить новую".into(),
            );
            return;
        }
        let recent = {
            let state = self.state.borrow();
            if state.session.is_none() {
                return;
            }
            state.download_folder.clone()
        };
        let folder = match recent.filter(|_| reuse_folder) {
            Some(path) => path,
            None => match download::pick_folder(crate::window_hwnd(&ui)) {
                Ok(Some(path)) => {
                    self.state.borrow_mut().download_folder = Some(path.clone());
                    ui.set_has_download_folder(true);
                    let _ = session::save_download_folder(&path);
                    path
                }
                Ok(None) => return,
                Err(_) => {
                    ui.set_message("Не удалось открыть выбор папки".into());
                    return;
                }
            },
        };
        self.downloads
            .borrow_mut()
            .pending
            .push_back(DownloadJob { source, folder });
        self.start_next_download(&ui);
        self.update_download_list(&ui);
    }

    fn update_download_list(&self, ui: &AppWindow) {
        let downloads = self.downloads.borrow();
        let pending: Vec<SharedString> = downloads
            .pending
            .iter()
            .map(|job| job.source.title().into())
            .collect();
        ui.set_pending_downloads(ModelRc::new(VecModel::from(pending)));
        ui.set_download_history(ModelRc::new(VecModel::from(
            downloads.history.iter().cloned().collect::<Vec<_>>(),
        )));
    }

    fn start_next_download(&self, ui: &AppWindow) {
        let Some(vk) = self
            .state
            .borrow()
            .session
            .as_ref()
            .map(|(vk, _)| vk.clone())
        else {
            return;
        };
        let (DownloadJob { source, folder }, control, can_pause) = {
            let mut downloads = self.downloads.borrow_mut();
            let Some(job) = downloads.take_next() else {
                return;
            };
            let current = downloads.current.as_ref().unwrap();
            (job, current.control.clone(), current.can_pause)
        };
        ui.set_download_busy(true);
        ui.set_download_can_pause(can_pause);
        ui.set_download_stopping(false);
        ui.set_download_paused(false);
        ui.set_download_status(format!("Скачиваем «{}»…", source.title()).into());
        let title = source.title().to_owned();
        let window = self.ui.clone();
        let started = std::thread::Builder::new()
            .name("music-download".into())
            .spawn(move || {
                let message = source
                    .run(&vk, &folder, &control, |status| {
                        let control = control.clone();
                        let _ = window.upgrade_in_event_loop(move |ui| {
                            if ui.get_signed_in() && !control.is_cancelled() {
                                ui.set_download_status(status.into());
                            }
                        });
                    })
                    .unwrap_or_else(|error| format!("Скачивание: {error}"));
                let _ = window.upgrade_in_event_loop(move |ui| {
                    ACTIVE.with(|active| {
                        if let Some(app) = active.borrow().upgrade() {
                            app.finish_download(&ui, format!("«{title}» — {message}").into());
                        }
                    });
                });
            });
        if started.is_err() {
            self.finish_download(ui, "Не удалось запустить скачивание".into());
        }
    }

    fn finish_download(&self, ui: &AppWindow, message: SharedString) {
        {
            let mut downloads = self.downloads.borrow_mut();
            if downloads.current.take().is_some_and(|job| job.visible) {
                downloads.history.push_front(message.clone());
                downloads.history.truncate(DOWNLOAD_HISTORY_LIMIT);
                ui.set_download_status(message);
            }
        }
        ui.set_download_busy(false);
        ui.set_download_stopping(false);
        ui.set_download_paused(false);
        ui.set_download_can_pause(false);
        self.start_next_download(ui);
        self.update_download_list(ui);
    }

    fn toggle_track_dislike(&self, index: i32) {
        let pending = uuid::Uuid::new_v4();
        let (vk, track, key, disliked) = {
            let mut state = self.state.borrow_mut();
            let track = if index < 0 {
                state.current.as_ref()
            } else {
                state.tracks.get(index as usize)
            };
            let (Some((vk, _)), Some(track)) = (state.session.as_ref(), track) else {
                return;
            };
            let key = (track.owner_id, track.id);
            if state.pending_dislikes.contains_key(&key) {
                return;
            }
            let values = (
                vk.clone(),
                track.clone(),
                key,
                !track_is_disliked(&state, track),
            );
            state.pending_dislikes.insert(key, pending);
            values
        };
        let window = self.ui.clone();
        let queued = self.network.send(Box::new(move || {
            let accepted = vk.set_dislike(&track, disliked).is_ok();
            let _ = window.upgrade_in_event_loop(move |ui| {
                ACTIVE.with(|active| {
                    let Some(app) = active.borrow().upgrade() else {
                        return;
                    };
                    let mut state = app.state.borrow_mut();
                    if state.pending_dislikes.get(&key) != Some(&pending) {
                        return;
                    }
                    state.pending_dislikes.remove(&key);
                    if !accepted {
                        ui.set_message("VK не подтвердил изменение оценки".into());
                        return;
                    }
                    state.disliked_tracks.insert(key, disliked);
                    let rows = ui.get_tracks();
                    for (index, track) in state.tracks.iter().enumerate() {
                        if (track.owner_id, track.id) == key {
                            if let Some(mut row) = rows.row_data(index) {
                                row.disliked = disliked;
                                rows.set_row_data(index, row);
                            }
                        }
                    }
                    refresh_now_reactions(&ui, &state);
                    ui.set_message(
                        if disliked {
                            "Отмечено «Не нравится»"
                        } else {
                            "Отметка снята"
                        }
                        .into(),
                    );
                });
            });
        }));
        if queued.is_err() {
            self.state.borrow_mut().pending_dislikes.remove(&key);
            if let Some(ui) = self.ui.upgrade() {
                ui.set_message("Не удалось отправить оценку".into());
            }
        }
    }

    fn toggle_skip_artist(&self, index: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        let track = if index < 0 {
            state.current.as_ref()
        } else {
            state.tracks.get(index as usize)
        };
        let Some(artist) = track
            .map(|track| track.artist.clone())
            .filter(|artist| !artist.is_empty())
        else {
            return;
        };
        let mut performers = state.skipped_performers.clone();
        let skipped = if performers.remove(&artist) {
            false
        } else {
            performers.insert(artist.clone());
            true
        };
        if session::save_skipped_performers(&performers).is_err() {
            ui.set_message("Не удалось сохранить настройку пропуска".into());
            return;
        }
        state.skipped_performers = performers;
        let rows = ui.get_tracks();
        for (index, track) in state.tracks.iter().enumerate() {
            if track.artist == artist {
                if let Some(mut row) = rows.row_data(index) {
                    row.skipped_artist = skipped;
                    rows.set_row_data(index, row);
                }
            }
        }
        refresh_now_reactions(&ui, &state);
        ui.set_message(
            if skipped {
                format!("Треки «{artist}» будут пропускаться")
            } else {
                format!("Треки «{artist}» снова воспроизводятся")
            }
            .into(),
        );
    }

    fn submit<T: Send + 'static>(
        &self,
        worker: &Worker,
        request: u64,
        current: Arc<AtomicU64>,
        task: impl FnOnce() -> Result<T> + Send + 'static,
        finish: fn(&Self, &AppWindow, Result<T>),
    ) {
        let ui = self.ui.clone();
        // The UI owns the controller. The worker returns only Send data.
        let _ = worker.send(Box::new(move || {
            if current.load(Ordering::Relaxed) != request {
                return;
            }
            let result = task();
            let _ = ui.upgrade_in_event_loop(move |ui| {
                if current.load(Ordering::Relaxed) == request {
                    ACTIVE.with(|active| {
                        if let Some(app) = active.borrow().upgrade() {
                            finish(&app, &ui, result);
                        }
                    });
                }
            });
        }));
    }

    fn fetch_cover(
        &self,
        vk: &Vk,
        url: String,
        size: u32,
        generation: &Arc<AtomicU64>,
        update: impl FnOnce(&AppWindow, slint::Image) + Send + 'static,
    ) {
        let request = generation.load(Ordering::Relaxed);
        let key = (url.clone(), size);
        if let Some(cover) = cache_get(&key) {
            if generation.load(Ordering::Relaxed) == request {
                if let Some(ui) = self.ui.upgrade() {
                    update(&ui, cover);
                }
            }
            return;
        }
        let mut waiter = CoverWaiter {
            generation: generation.clone(),
            request,
            update: Box::new(update),
        };
        let mut requests = self.cover_requests.borrow_mut();
        if let Some(pending) = requests.get(&key) {
            match pending.subscribe(waiter) {
                Ok(()) => return,
                Err(rejected) => waiter = rejected,
            }
        }
        let pending = Arc::new(CoverRequest::new(waiter));
        requests.insert(key.clone(), pending.clone());
        drop(requests);
        let ui = self.ui.clone();
        let vk = vk.clone();
        let finished_key = key.clone();
        if self
            .artwork
            .send(Box::new(move || {
                let pixels = pending
                    .start()
                    .then(|| vk.cover(&url, size).ok())
                    .flatten()
                    .map(|cover| {
                        slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(
                            &cover.rgb,
                            cover.width,
                            cover.height,
                        )
                    });
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    ACTIVE.with(|active| {
                        if let Some(app) = active.borrow().upgrade() {
                            app.finish_cover(&ui, finished_key, &pending, pixels);
                        }
                    });
                });
            }))
            .is_err()
        {
            self.cover_requests.borrow_mut().remove(&key);
        }
    }

    fn finish_cover(
        &self,
        ui: &AppWindow,
        key: CoverKey,
        pending: &Arc<CoverRequest>,
        pixels: Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>>,
    ) {
        {
            let mut requests = self.cover_requests.borrow_mut();
            if requests
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, pending))
            {
                requests.remove(&key);
            }
        }
        let mut waiters = pending
            .finish()
            .into_iter()
            .filter(CoverWaiter::current)
            .peekable();
        if let Some(pixels) = pixels.filter(|_| waiters.peek().is_some()) {
            let image = slint::Image::from_rgb8(pixels);
            cache_put(key, image.clone());
            for waiter in waiters {
                if waiter.current() {
                    (waiter.update)(ui, image.clone());
                }
            }
        }
    }
}

thread_local! {
    static ACTIVE: RefCell<RcWeak<Controller>> = const { RefCell::new(RcWeak::new()) };
}

fn repeat_mode_ui(mode: Repeat) -> i32 {
    match mode {
        Repeat::Shuffle => 0,
        Repeat::All => 1,
        Repeat::One => 2,
    }
}

fn valid_playlist_draft(draft: &PlaylistDraft) -> bool {
    !draft.title.is_empty()
        && draft.title.chars().count() <= 1024
        && draft.description.chars().count() <= 1024
}

fn worker() -> Worker {
    Worker::new(1)
}

fn start_workers(threads: usize) -> mpsc::Sender<Job> {
    let (send, receive) = mpsc::channel::<Job>();
    if threads == 1 {
        std::thread::spawn(move || {
            while let Ok(job) = receive.recv() {
                job();
            }
        });
        return send;
    }
    let receive = Arc::new(Mutex::new(receive));
    for _ in 0..threads {
        let receive = Arc::clone(&receive);
        std::thread::spawn(move || loop {
            let job = receive
                .lock()
                .ok()
                .and_then(|receiver| receiver.recv().ok());
            match job {
                Some(job) => job(),
                None => break,
            }
        });
    }
    send
}

fn fetch_wave(
    vk: &Vk,
    own_music: bool,
    append: bool,
    options: &MixOptions,
    request: u64,
    current: &AtomicU64,
) -> Result<Vec<Track>> {
    anyhow::ensure!(
        current.load(Ordering::Relaxed) == request,
        "Запрос волны отменён"
    );
    vk.stream_mix(own_music, append, options)
}

fn next_request(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

fn duration_text(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn set_lyric_position(ui: &AppWindow, lyrics: &[TimedLine], position: Duration) {
    let position = position.as_millis().min(u128::from(u64::MAX)) as u64;
    let row = lyrics.partition_point(|line| line.begin <= position);
    let active_index = row as i32 - 1;
    let active = row.checked_sub(1).and_then(|index| lyrics.get(index));
    let fill = active.map_or(0.0, |line| {
        position.saturating_sub(line.begin) as f32
            / line.end.saturating_sub(line.begin).max(1) as f32
    });
    ui.set_lyrics_fill(fill.clamp(0.0, 1.0));
    let syllables = active.map_or(&[][..], |line| line.syllables.as_slice());
    // BetterLyric applies the default scale and glow to fragments held for at least 700 ms.
    let held =
        |syllable: &crate::vk::LyricSyllable| syllable.end.saturating_sub(syllable.begin) >= 700;
    let model = ui.get_lyrics_words();
    let same_fragments = ui.get_lyrics_active() == active_index
        && model.row_count() == syllables.len()
        && model.iter().zip(syllables).all(|(word, syllable)| {
            let text = syllable.text.trim_end();
            word.text.as_str() == text && word.space_after == (text.len() < syllable.text.len())
        });
    if same_fragments {
        for (index, (mut word, syllable)) in model.iter().zip(syllables).enumerate() {
            let fill = lyric_fragment_fill(position, syllable.begin, syllable.end);
            let held = held(syllable);
            if word.fill != fill || word.held != held {
                word.fill = fill;
                word.held = held;
                model.set_row_data(index, word);
            }
        }
    } else {
        let words: Vec<_> = syllables
            .iter()
            .map(|syllable| {
                let text = syllable.text.trim_end();
                LyricWord {
                    text: text.into(),
                    space_after: text.len() < syllable.text.len(),
                    fill: lyric_fragment_fill(position, syllable.begin, syllable.end),
                    held: held(syllable),
                }
            })
            .collect();
        ui.set_lyrics_words(ModelRc::new(VecModel::from(words)));
    }
    ui.set_lyrics_active(active_index);
    // Точки паузы: съезжаются ровно к началу следующей строки.
    let (pause_row, pause_fill) = crate::vk::pause_hint(lyrics, position)
        .map_or((-1, 0.0), |(index, fill)| (index as i32, fill));
    ui.set_lyrics_pause_row(pause_row);
    ui.set_lyrics_pause_fill(pause_fill);
}

fn lyric_fragment_fill(position: u64, begin: u64, end: u64) -> f32 {
    (position.saturating_sub(begin) as f32 / end.saturating_sub(begin).max(1) as f32)
        .clamp(0.0, 1.0)
}

/// Разбирает звук трека один раз и кэширует результат: тишину и атаки.
fn track_analysis(track: &Track) -> Option<crate::align::Analysis> {
    let id = format!("{}-v6", track.full_id());
    if let Some(analysis) = session::load_alignment(&id) {
        return Some(analysis);
    }
    let analysis = crate::align::download_and_analyze(&track.url).ok()?;
    let _ = session::save_alignment(&id, &analysis);
    Some(analysis)
}

fn home_banner_actions(state: &State, entry: &HomeEntry) -> ModelRc<SharedString> {
    let pending = entry.kind == HomeShelfKind::CuratorBanner
        && state.session.as_ref().is_some_and(|(_, profile)| {
            state
                .curator_updates
                .contains(&(profile.id, entry.id.clone()))
        });
    let labels: Vec<_> = entry
        .buttons
        .iter()
        .map(|button| {
            if pending {
                SharedString::from("Секунду…")
            } else {
                SharedString::from(button.label())
            }
        })
        .collect();
    ModelRc::new(VecModel::from(labels))
}

fn shelf_card_limit(route: &Route, kind: HomeShelfKind) -> usize {
    if matches!(
        kind,
        HomeShelfKind::Concerts
            | HomeShelfKind::ConcertList
            | HomeShelfKind::Merch
            | HomeShelfKind::MerchDouble
            | HomeShelfKind::Suggestions
            | HomeShelfKind::SuggestionList
            | HomeShelfKind::Videos
            | HomeShelfKind::VideoList
    ) || (matches!(route, Route::Artist(..))
        && matches!(kind, HomeShelfKind::Tracks | HomeShelfKind::TracksFull))
    {
        usize::MAX
    } else {
        12
    }
}

fn append_home_shelves(ui: &AppWindow, state: &mut State, shelves: Vec<HomeShelf>) {
    let model = ui.get_home_shelves();
    let mut offset = model
        .iter()
        .last()
        .map_or(0, |shelf| shelf.offset + shelf.extent);
    let mut rows = Vec::new();
    for shelf in shelves {
        if shelf.kind == HomeShelfKind::Separator {
            rows.push(HomeShelfRow {
                title: SharedString::default(),
                kind: 9,
                offset,
                extent: 21,
                selected: 0,
                actions: ModelRc::default(),
                cards: ModelRc::default(),
            });
            offset += 21;
            continue;
        }
        let cards: Vec<_> = shelf
            .ids
            .iter()
            .filter_map(|id| {
                let (kind, index, title, subtitle) =
                    match shelf.kind {
                        HomeShelfKind::Tracks | HomeShelfKind::TracksFull => {
                            let (index, track) = state
                                .tracks
                                .iter()
                                .enumerate()
                                .find(|(_, row)| row.full_id() == *id)?;
                            (
                                if shelf.kind == HomeShelfKind::TracksFull {
                                    5
                                } else {
                                    0
                                },
                                index,
                                track.title.as_str(),
                                track.artist.as_str(),
                            )
                        }
                        HomeShelfKind::Collections => {
                            let (owner, item) = id.split_once('_')?;
                            let (owner, item) =
                                (owner.parse::<i64>().ok()?, item.parse::<i64>().ok()?);
                            let (index, list) = state
                                .playlists
                                .iter()
                                .enumerate()
                                .find(|(_, list)| list.owner_id == owner && list.id == item)?;
                            (
                                1,
                                index,
                                list.title.as_str(),
                                list.subtitle.as_deref().unwrap_or(""),
                            )
                        }
                        HomeShelfKind::Artists => {
                            let (index, artist) = state
                                .artists
                                .iter()
                                .enumerate()
                                .find(|(_, artist)| artist.id == *id)?;
                            (2, index, artist.name.as_str(), "")
                        }
                        HomeShelfKind::Links | HomeShelfKind::Banners => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == shelf.kind && entry.id == *id
                                })?;
                            let kind = if shelf.kind == HomeShelfKind::Links {
                                3
                            } else {
                                4
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Texts | HomeShelfKind::Buttons | HomeShelfKind::Title => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == shelf.kind && entry.id == *id
                                })?;
                            let kind = match shelf.kind {
                                HomeShelfKind::Texts => 6,
                                HomeShelfKind::Buttons => 7,
                                _ => 8,
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::ArtistBanner | HomeShelfKind::CuratorBanner => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == shelf.kind && entry.id == *id
                                })?;
                            let kind = if shelf.kind == HomeShelfKind::ArtistBanner {
                                10
                            } else {
                                11
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Concerts | HomeShelfKind::ConcertList => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == HomeShelfKind::Concerts && entry.id == *id
                                })?;
                            let kind = if shelf.kind == HomeShelfKind::ConcertList {
                                13
                            } else {
                                12
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Merch | HomeShelfKind::MerchDouble => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == HomeShelfKind::Merch && entry.id == *id
                                })?;
                            let kind = if shelf.kind == HomeShelfKind::MerchDouble {
                                15
                            } else {
                                14
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Community | HomeShelfKind::MusicOwner => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == shelf.kind && entry.id == *id
                                })?;
                            let kind = if shelf.kind == HomeShelfKind::Community {
                                16
                            } else {
                                17
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Suggestions
                        | HomeShelfKind::SuggestionList
                        | HomeShelfKind::Placeholder => {
                            let (kind, entry_kind) = match shelf.kind {
                                HomeShelfKind::Suggestions => (18, HomeShelfKind::Suggestions),
                                HomeShelfKind::SuggestionList => (19, HomeShelfKind::Suggestions),
                                _ => (20, HomeShelfKind::Placeholder),
                            };
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == entry_kind && entry.id == *id
                                })?;
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Videos | HomeShelfKind::VideoList => {
                            let (index, entry) =
                                state.home_entries.iter().enumerate().find(|(_, entry)| {
                                    entry.kind == HomeShelfKind::Videos && entry.id == *id
                                })?;
                            let kind = if shelf.kind == HomeShelfKind::VideoList {
                                22
                            } else {
                                21
                            };
                            (kind, index, entry.title.as_str(), entry.subtitle.as_str())
                        }
                        HomeShelfKind::Separator => return None,
                    };
                let entry =
                    matches!(kind, 3 | 4 | 6..=8 | 10..=22).then(|| &state.home_entries[index]);
                let index = index as i32;
                if !state.home_seen.insert((shelf.title.clone(), kind, index)) {
                    return None;
                }
                Some(HomeCard {
                    kind,
                    index,
                    title: title.into(),
                    subtitle: subtitle.into(),
                    description: entry.map_or("", |entry| &entry.description).into(),
                    can_open: entry.is_none_or(|entry| entry.destination.is_some()),
                    cover: slint::Image::default(),
                    concert: entry.and_then(|entry| entry.concert.as_ref()).map_or_else(
                        ConcertRowDetails::default,
                        |concert| ConcertRowDetails {
                            date_badge: concert.date_badge.as_str().into(),
                            price: concert.price.as_str().into(),
                            purchase_label: concert.purchase_label.as_str().into(),
                            can_purchase: concert.purchase_url.is_some(),
                        },
                    ),
                    merch: entry.and_then(|entry| entry.merch.as_ref()).map_or_else(
                        MerchRowDetails::default,
                        |item| MerchRowDetails {
                            available: item.available,
                            favorite: item.favorite,
                            pending: state.session.as_ref().is_some_and(|(_, profile)| {
                                state.product_updates.contains(&(
                                    profile.id,
                                    item.owner,
                                    item.product,
                                ))
                            }),
                        },
                    ),
                })
            })
            .take(shelf_card_limit(&state.route, shelf.kind))
            .collect();
        let list_row = match shelf.kind {
            HomeShelfKind::ConcertList => Some((13, 126)),
            HomeShelfKind::VideoList => Some((22, 236)),
            _ => None,
        };
        if let Some((kind, height)) = list_row {
            for (index, card) in cards.into_iter().enumerate() {
                let title = if index == 0 { shelf.title.as_str() } else { "" };
                let extent = height + if title.is_empty() { 0 } else { 42 };
                rows.push(HomeShelfRow {
                    title: title.into(),
                    kind,
                    offset,
                    extent,
                    cards: ModelRc::new(VecModel::from(vec![card])),
                    ..Default::default()
                });
                offset += extent;
            }
            continue;
        }
        if !cards.is_empty() {
            let kind = cards[0].kind;
            let actions = if matches!(kind, 10 | 11) {
                home_banner_actions(state, &state.home_entries[cards[0].index as usize])
            } else {
                ModelRc::default()
            };
            let heading_height = if shelf.title.is_empty() { 0 } else { 42 };
            let extent = match kind {
                0 => 197 + heading_height,
                3 => 86 + heading_height,
                4 => 510,
                5 => 8 + heading_height + cards.len() as i32 * 60,
                6 => ((cards[0].title.chars().count() / 100 + 1).min(8) as i32) * 28 + 12,
                7 => 75,
                8 => {
                    if cards[0].subtitle.is_empty() {
                        56
                    } else {
                        84
                    }
                }
                10 | 11 => 468,
                12 => 139 + heading_height,
                15 if cards.len() > 1 => 542 + heading_height,
                16 | 17 => 146 + heading_height,
                18 => 60 + heading_height,
                19 => cards.len() as i32 * 52 + 8 + heading_height,
                20 => {
                    let lines = ((cards[0].title.chars().count() / 55) as i32 + 1).min(8);
                    42 + lines * 22 + heading_height
                }
                21 => 246 + heading_height,
                _ => 272 + heading_height,
            };
            rows.push(HomeShelfRow {
                title: shelf.title.into(),
                kind,
                offset,
                extent,
                selected: 0,
                actions,
                cards: ModelRc::new(VecModel::from(cards)),
            });
            offset += extent;
        }
    }
    if let Some(model) = model.as_any().downcast_ref::<VecModel<HomeShelfRow>>() {
        for shelf in rows {
            model.push(shelf);
        }
    } else {
        ui.set_home_shelves(ModelRc::new(VecModel::from(rows)));
    }
}

fn append_artists(ui: &AppWindow, state: &mut State, artists: Vec<Artist>) {
    if artists.is_empty() {
        return;
    }
    let mut seen: HashSet<_> = state
        .artists
        .iter()
        .map(|artist| artist.id.clone())
        .collect();
    let items: Vec<_> = artists
        .into_iter()
        .filter(|artist| !artist.id.is_empty() && seen.insert(artist.id.clone()))
        .collect();
    let rows = items.iter().map(|artist| ArtistRow {
        name: artist.name.as_str().into(),
        cover: slint::Image::default(),
    });
    if state.artists.is_empty() {
        ui.set_artists(ModelRc::new(VecModel::from(rows.collect::<Vec<_>>())));
    } else if let Some(model) = ui
        .get_artists()
        .as_any()
        .downcast_ref::<VecModel<ArtistRow>>()
    {
        for row in rows {
            model.push(row);
        }
    }
    state.artists.extend(items);
}

fn append_playlists(ui: &AppWindow, state: &mut State, playlists: Vec<Playlist>) {
    let mut seen: HashSet<_> = state
        .playlists
        .iter()
        .map(|row| (row.owner_id, row.id))
        .collect();
    let items: Vec<_> = playlists
        .into_iter()
        .filter(|row| seen.insert((row.owner_id, row.id)))
        .collect();
    let rows = items.iter().map(|playlist| PlaylistRow {
        title: playlist.title.as_str().into(),
        subtitle: playlist
            .subtitle
            .as_deref()
            .filter(|text| !text.is_empty())
            .map_or_else(
                || SharedString::from(format!("Треков: {}", playlist.count)),
                SharedString::from,
            ),
        year: playlist
            .year
            .filter(|&year| year > 0)
            .map_or_else(SharedString::default, |year| {
                SharedString::from(year.to_string())
            }),
        cover: slint::Image::default(),
    });
    if state.playlists.is_empty() {
        ui.set_playlists(ModelRc::new(VecModel::from(rows.collect::<Vec<_>>())));
    } else if let Some(model) = ui
        .get_playlists()
        .as_any()
        .downcast_ref::<VecModel<PlaylistRow>>()
    {
        for row in rows {
            model.push(row);
        }
    }
    state.playlists.extend(items);
}

fn track_is_saved(state: &State, track: &Track) -> bool {
    state.session.as_ref().is_some_and(|(_, profile)| {
        state
            .library_marks
            .saved_id(profile.id, (track.owner_id, track.id))
            .is_some()
    })
}

fn track_is_disliked(state: &State, track: &Track) -> bool {
    state
        .disliked_tracks
        .get(&(track.owner_id, track.id))
        .copied()
        .unwrap_or(track.dislike)
}

fn refresh_now_reactions(ui: &AppWindow, state: &State) {
    ui.set_now_liked(
        state
            .current
            .as_ref()
            .is_some_and(|track| track_is_saved(state, track)),
    );
    ui.set_now_disliked(
        state
            .current
            .as_ref()
            .is_some_and(|track| track_is_disliked(state, track)),
    );
    ui.set_now_skip_artist(
        state
            .current
            .as_ref()
            .is_some_and(|track| state.skipped_performers.contains(&track.artist)),
    );
}

fn refresh_track_saves(ui: &AppWindow, state: &State) {
    let model = ui.get_tracks();
    for (index, track) in state.tracks.iter().enumerate() {
        if let Some(mut row) = model.row_data(index) {
            let saved = track_is_saved(state, track);
            if row.saved != saved {
                row.saved = saved;
                model.set_row_data(index, row);
            }
        }
    }
    refresh_now_reactions(ui, state);
}

fn append_tracks(ui: &AppWindow, state: &mut State, tracks: Vec<Track>) {
    let rows = tracks.iter().map(|track| TrackRow {
        cover: slint::Image::default(),
        title: track.title.as_str().into(),
        artist: track.artist.as_str().into(),
        duration: duration_text(track.duration).into(),
        has_album: track
            .album
            .as_ref()
            .is_some_and(|album| album.id.is_some() && album.owner_id.is_some()),
        has_artists: track.artists().next().is_some() || !track.artist.trim().is_empty(),
        saved: track_is_saved(state, track),
        disliked: track_is_disliked(state, track),
        skipped_artist: state.skipped_performers.contains(&track.artist),
        selected: false,
    });
    if state.tracks.is_empty() {
        ui.set_tracks(ModelRc::new(VecModel::from(rows.collect::<Vec<_>>())));
    } else if let Some(model) = ui
        .get_tracks()
        .as_any()
        .downcast_ref::<VecModel<TrackRow>>()
    {
        for row in rows {
            model.push(row);
        }
    }
    state.tracks.extend(tracks);
    set_active_row(ui, state);
}

fn set_selected_rows(ui: &AppWindow, indices: impl IntoIterator<Item = usize>, selected: bool) {
    let model = ui.get_tracks();
    for index in indices {
        if let Some(mut row) = model.row_data(index) {
            if row.selected != selected {
                row.selected = selected;
                model.set_row_data(index, row);
            }
        }
    }
}

fn update_queue(ui: &AppWindow, queue: &Queue) {
    let rows = queue.entries().map(queue_row).collect::<Vec<_>>();
    ui.set_queue_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_queue_current(queue.position().map_or(-1, |position| position as i32));
}

fn append_queue(ui: &AppWindow, queue: &Queue, first_row: usize) {
    let rows = ui.get_queue_rows();
    if let Some(model) = rows.as_any().downcast_ref::<VecModel<TrackRow>>() {
        for track in queue.entries().skip(first_row) {
            model.push(queue_row(track));
        }
    } else {
        update_queue(ui, queue);
    }
}

fn queue_row(track: &Track) -> TrackRow {
    TrackRow {
        cover: slint::Image::default(),
        title: track.title.as_str().into(),
        artist: track.artist.as_str().into(),
        duration: duration_text(track.duration).into(),
        has_album: false,
        has_artists: false,
        saved: false,
        disliked: false,
        skipped_artist: false,
        selected: false,
    }
}

fn show_qr_event(ui: &AppWindow, event: qr::Event) {
    match event {
        qr::Event::Code { width, rgb } => {
            let pixels =
                slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&rgb, width, width);
            ui.set_qr_image(slint::Image::from_rgb8(pixels));
        }
        qr::Event::Status { text, needs_code } => {
            ui.set_qr_status(text.into());
            ui.set_qr_needs_code(needs_code);
        }
    }
}

fn set_active_row(ui: &AppWindow, state: &State) {
    let row = state.current.as_ref().and_then(|current| {
        state
            .tracks
            .iter()
            .position(|track| track.id == current.id && track.owner_id == current.owner_id)
    });
    ui.set_active_row(row.map_or(-1, |row| row as i32));
}
