use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::{session, web};

const API: &str = "https://api.vk.ru/method";
const API_VERSION: &str = "5.199";

#[derive(Clone, Deserialize)]
pub struct Profile {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
}

impl Profile {
    pub fn name(&self) -> String {
        format!("{} {}", self.first_name, self.last_name)
    }
}

#[derive(Clone, Default, Deserialize)]
pub struct Track {
    pub id: i64,
    pub owner_id: i64,
    pub title: String,
    pub artist: String,
    pub duration: u32,
    #[serde(default, deserialize_with = "vk_flag")]
    pub dislike: bool,
    #[serde(default)]
    pub url: String,
    pub album: Option<Album>,
    pub thumb: Option<Photo>,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) main_artists: Vec<Artist>,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) featured_artists: Vec<Artist>,
    #[serde(default)]
    pub access_key: String,
    pub lyrics_id: Option<i64>,
    pub release_audio_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct UnavailableAudio {
    pub(crate) key: (i64, i64),
    reason: &'static str,
}

impl std::fmt::Display for UnavailableAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)
    }
}

impl std::error::Error for UnavailableAudio {}

impl Track {
    pub fn artists(&self) -> impl Iterator<Item = (&Artist, bool)> {
        self.main_artists
            .iter()
            .map(|artist| (artist, false))
            .chain(self.featured_artists.iter().map(|artist| (artist, true)))
            .filter(|(artist, _)| !artist.id.trim().is_empty() && !artist.name.trim().is_empty())
    }

    pub fn full_id(&self) -> String {
        format!("{}_{}", self.owner_id, self.id)
    }

    pub fn cover_url(&self, playback: bool) -> Option<&str> {
        let pick: fn(&Photo) -> Option<&str> = if playback {
            Photo::url
        } else {
            Photo::thumbnail_url
        };
        self.thumb
            .as_ref()
            .and_then(pick)
            .or_else(|| self.album.as_ref()?.thumb.as_ref().and_then(pick))
    }
}

#[derive(Clone, Deserialize)]
pub struct Playlist {
    pub id: i64,
    pub owner_id: i64,
    pub title: String,
    #[serde(default, deserialize_with = "null_default")]
    pub description: String,
    #[serde(default, deserialize_with = "null_default")]
    pub count: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub access_key: String,
    pub photo: Option<Photo>,
    #[serde(default, deserialize_with = "null_default")]
    pub thumbs: Vec<Photo>,
    pub subtitle: Option<String>,
    pub year: Option<u32>,
    pub original: Option<PlaylistRef>,
    permissions: Option<PlaylistPermissions>,
    #[serde(default, deserialize_with = "vk_flag")]
    pub no_discover: bool,
}

#[derive(Clone, Deserialize)]
struct PlaylistPermissions {
    #[serde(default, deserialize_with = "vk_flag")]
    edit: bool,
}

#[derive(Clone, Deserialize)]
pub struct PlaylistRef {
    #[serde(rename = "playlist_id", alias = "id")]
    pub id: i64,
    pub owner_id: i64,
    #[serde(default)]
    pub access_key: String,
}

impl Playlist {
    pub fn from_catalog_link(owner_id: i64, id: i64, access_key: String, title: String) -> Self {
        Self {
            id,
            owner_id,
            access_key,
            title,
            description: String::new(),
            count: 0,
            photo: None,
            thumbs: Vec::new(),
            subtitle: None,
            year: None,
            original: None,
            permissions: None,
            no_discover: false,
        }
    }

    pub fn owned_by(&self, user: i64) -> bool {
        self.owner_id == user && self.original.is_none()
    }

    pub fn editable_by(&self, user: i64) -> bool {
        self.permissions
            .as_ref()
            .map_or_else(|| self.owned_by(user), |permissions| permissions.edit)
    }

    pub fn cover_url(&self) -> Option<&str> {
        self.photo
            .as_ref()
            .and_then(Photo::url)
            .or_else(|| self.thumbs.iter().find_map(Photo::url))
    }
}

pub struct PlaylistPage {
    pub rows: Vec<Playlist>,
    pub next_offset: usize,
    pub more: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CatalogCursor {
    pub(crate) section: String,
    pub(crate) start: String,
}

#[derive(Clone, Copy)]
pub enum CatalogView {
    Collections,
    Artists,
    ArtistPage,
    ArtistTracks,
    Home,
    SearchLanding,
}

impl CatalogView {
    pub(crate) fn has_shelves(self) -> bool {
        matches!(self, Self::Home | Self::ArtistPage | Self::SearchLanding)
    }
}

#[derive(Default)]
pub struct CatalogPage {
    pub rows: Vec<Playlist>,
    pub artists: Vec<Artist>,
    pub tracks: Vec<Track>,
    pub next: Vec<CatalogCursor>,
    pub shelves: Vec<HomeShelf>,
    pub home_entries: Vec<HomeEntry>,
}

pub struct HomeShelf {
    pub title: String,
    pub kind: HomeShelfKind,
    pub ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HomeShelfKind {
    Tracks,
    Collections,
    Artists,
    Links,
    Banners,
    TracksFull,
    Texts,
    Buttons,
    Title,
    Separator,
    ArtistBanner,
    CuratorBanner,
    Concerts,
    ConcertList,
    Merch,
    MerchDouble,
    Community,
    MusicOwner,
    Suggestions,
    SuggestionList,
    Placeholder,
    Videos,
    VideoList,
}

#[derive(Clone)]
pub enum HomeDestination {
    Library,
    Artist(String),
    Playlist {
        owner: i64,
        id: i64,
        access_key: String,
    },
    Section(String),
    CatalogUrl(String),
    SearchSuggestion {
        query: String,
        context: Option<String>,
    },
    Browser(reqwest::Url),
}

pub struct HomeEntry {
    pub kind: HomeShelfKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub destination: Option<HomeDestination>,
    pub buttons: Vec<HomeButton>,
    pub concert: Option<ConcertDetails>,
    pub merch: Option<MerchDetails>,
    photos: Vec<ArtistPhoto>,
}

pub struct ConcertDetails {
    pub date_badge: String,
    pub price: String,
    pub purchase_label: String,
    pub purchase_url: Option<reqwest::Url>,
}

pub struct MerchDetails {
    pub owner: i64,
    pub product: i64,
    pub available: bool,
    pub favorite: bool,
}

#[derive(Deserialize)]
struct CatalogCommunity {
    id: i64,
    name: String,
    screen_name: Option<String>,
    members_count: Option<u64>,
    photo_200: Option<String>,
    photo_100: Option<String>,
}

#[derive(Deserialize)]
struct CatalogGroupItem {
    id: i64,
}

#[derive(Deserialize)]
struct CatalogMusicOwner {
    id: String,
    title: Option<String>,
    subtitle: Option<String>,
    image: Option<Vec<ArtistPhoto>>,
    url: Option<String>,
}

#[derive(Deserialize)]
struct CatalogSuggestion {
    id: Option<String>,
    title: String,
    subtitle: Option<String>,
    context: Option<String>,
}

#[derive(Deserialize)]
struct CatalogPlaceholder {
    id: String,
    title: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct CatalogVideo {
    owner_id: i64,
    id: i64,
    title: Option<String>,
    main_artists: Option<Vec<CatalogName>>,
    genres: Option<Vec<CatalogName>>,
    image: Option<Vec<ArtistPhoto>>,
    first_frame: Option<Vec<ArtistPhoto>>,
    player: Option<String>,
}

#[derive(Deserialize)]
struct CatalogName {
    name: Option<String>,
}

#[derive(Deserialize)]
struct MarketItem {
    id: i64,
    owner_id: i64,
    title: Option<String>,
    description: Option<String>,
    price: Option<MarketPrice>,
    thumb_photo: Option<String>,
    thumb: Option<Vec<ArtistPhoto>>,
    market_url: Option<String>,
    url: Option<String>,
    availability: Option<i64>,
    #[serde(default, deserialize_with = "vk_flag")]
    is_favorite: bool,
}

#[derive(Deserialize)]
struct MarketPrice {
    text: Option<String>,
    amount: Option<String>,
    currency: Option<MarketCurrency>,
}

#[derive(Deserialize)]
struct MarketCurrency {
    title: Option<String>,
}

impl MarketPrice {
    fn formatted(self) -> Option<String> {
        if let Some(text) = self.text.filter(|text| !text.trim().is_empty()) {
            return Some(text);
        }
        let amount: u64 = self.amount?.parse().ok()?;
        let currency = self.currency?.title?;
        Some(format!("{}.{:02} {currency}", amount / 100, amount % 100))
    }
}

#[derive(Deserialize)]
struct Concert {
    concert_data: ConcertData,
    purchase_action: Option<HomeButton>,
}

#[derive(Deserialize)]
struct ConcertData {
    id: String,
    title: Option<String>,
    place_title: Option<String>,
    city: Option<ConcertCity>,
    min_price: Option<i64>,
    start_datetime: Option<String>,
    page_url: Option<String>,
    image: Option<Vec<ArtistPhoto>>,
}

#[derive(Deserialize)]
struct ConcertCity {
    title: Option<String>,
}

#[derive(Deserialize)]
struct HomeLink {
    id: String,
    title: Option<String>,
    subtitle: Option<String>,
    url: Option<String>,
    image: Option<Vec<ArtistPhoto>>,
    meta: Option<HomeLinkMeta>,
}

#[derive(Deserialize)]
struct HomeLinkMeta {
    content_type: Option<String>,
    track_code: Option<String>,
}

#[derive(Deserialize)]
struct HomeBanner {
    id: i64,
    title: Option<String>,
    text: Option<String>,
    subtext: Option<String>,
    images: Option<Vec<ArtistPhoto>>,
    click_action: Option<HomeButton>,
    buttons: Option<Vec<HomeButton>>,
}

#[derive(Deserialize)]
struct Curator {
    id: i64,
    name: Option<String>,
    photo: Option<Vec<ArtistPhoto>>,
    #[serde(default, deserialize_with = "vk_flag")]
    is_followed: bool,
}

#[derive(Clone, Deserialize)]
pub struct HomeButton {
    section_id: Option<String>,
    pub action: Option<HomeAction>,
    title: Option<String>,
    pub block_id: Option<String>,
    pub artist_id: Option<String>,
    #[serde(default, deserialize_with = "vk_flag")]
    is_following: bool,
}

impl HomeButton {
    pub fn following(&self) -> bool {
        self.is_following
    }

    pub fn set_following(&mut self, following: bool) {
        self.is_following = following;
    }

    /// Подпись кнопки по типу действия, как `BlockButtonView.xaml.cs`.
    pub fn label(&self) -> String {
        let kind = self
            .action
            .as_ref()
            .and_then(|action| action.kind.as_deref())
            .unwrap_or_default();
        match kind {
            "toggle_artist_subscription" | "toggle_curator_subscription" => if self.is_following {
                "Отписаться"
            } else {
                "Подписаться"
            }
            .into(),
            "play_shuffled_audios_from_block" => "Перемешать все".into(),
            "create_playlist" => "Создать плейлист".into(),
            "play_audios_from_block" => "Слушать всё".into(),
            "open_section" => self
                .title
                .clone()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| "Открыть".into()),
            "music_follow_owner" => if self.is_following {
                "Вы подписаны на музыку"
            } else {
                "Подписаться на музыку"
            }
            .into(),
            "open_url" => self.title.clone().unwrap_or_default(),
            _ => self.title.clone().unwrap_or_default(),
        }
    }

    /// Переход кнопки блока `action`/`none`: section_id, open_section или ссылка.
    pub(crate) fn destination(&self) -> Option<HomeDestination> {
        if let Some(id) = self.section_id.as_deref().filter(|id| !id.is_empty()) {
            return Some(HomeDestination::Section(id.to_owned()));
        }
        let action = self.action.as_ref()?;
        if action.kind.as_deref() == Some("open_section") {
            return action
                .target
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| HomeDestination::Section(id.to_owned()));
        }
        action
            .url
            .as_deref()
            .and_then(|url| home_destination(url, None))
    }
}

#[derive(Clone, Deserialize)]
pub struct HomeAction {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    target: Option<String>,
    url: Option<String>,
}

impl HomeEntry {
    pub fn cover_url(&self, size: u32) -> Option<&str> {
        choose_photo(&self.photos, size)
    }

    fn link(link: HomeLink) -> Self {
        let kind = link
            .meta
            .as_ref()
            .and_then(|meta| meta.content_type.as_deref());
        let destination = if kind == Some("custom") {
            link.meta
                .and_then(|meta| meta.track_code)
                .filter(|id| !id.is_empty())
                .map(HomeDestination::Section)
        } else {
            link.url
                .as_deref()
                .and_then(|url| home_destination(url, kind))
        };
        Self {
            kind: HomeShelfKind::Links,
            id: link.id,
            title: link.title.unwrap_or_else(|| "Открыть".into()),
            subtitle: link.subtitle.unwrap_or_default(),
            description: String::new(),
            buttons: Vec::new(),
            concert: None,
            merch: None,
            photos: link.image.unwrap_or_default(),
            destination,
        }
    }

    fn banner(banner: HomeBanner) -> Self {
        let destination = banner
            .click_action
            .into_iter()
            .chain(banner.buttons.clone().into_iter().flatten())
            .find_map(|button| {
                if let Some(id) = button.section_id.filter(|id| !id.is_empty()) {
                    return Some(HomeDestination::Section(id));
                }
                let action = button.action?;
                if action.kind.as_deref() == Some("open_section") {
                    return action
                        .target
                        .filter(|id| !id.is_empty())
                        .map(HomeDestination::Section);
                }
                action
                    .url
                    .as_deref()
                    .and_then(|url| home_destination(url, None))
            });
        Self {
            kind: HomeShelfKind::Banners,
            id: banner.id.to_string(),
            title: banner.title.unwrap_or_default(),
            subtitle: banner.text.unwrap_or_default(),
            description: banner.subtext.unwrap_or_default(),
            buttons: banner.buttons.unwrap_or_default(),
            concert: None,
            merch: None,
            photos: banner.images.unwrap_or_default(),
            destination,
        }
    }

    fn concert(concert: Concert) -> Self {
        let data = concert.concert_data;
        let page_url = data.page_url.as_deref().and_then(secure_web_url);
        let purchase_url = concert
            .purchase_action
            .as_ref()
            .and_then(|button| button.action.as_ref()?.url.as_deref())
            .and_then(secure_web_url)
            .or_else(|| page_url.clone());
        let purchase_label = concert
            .purchase_action
            .and_then(|button| button.title)
            .unwrap_or_else(|| "Купить".into());
        let (date, date_badge) = concert_date(data.start_datetime.as_deref());
        let city = data
            .city
            .and_then(|city| city.title)
            .unwrap_or_else(|| "Город не указан".into());
        let price = data
            .min_price
            .filter(|price| *price > 0)
            .map_or_else(|| "Цена не указана".into(), |price| format!("от {price} ₽"));
        Self {
            kind: HomeShelfKind::Concerts,
            id: data.id,
            title: data.title.unwrap_or_else(|| "Концерт".into()),
            subtitle: data.place_title.unwrap_or_default(),
            description: format!("{city} • {date}"),
            destination: page_url.map(HomeDestination::Browser),
            buttons: Vec::new(),
            concert: Some(ConcertDetails {
                date_badge,
                price,
                purchase_label,
                purchase_url,
            }),
            merch: None,
            photos: data.image.unwrap_or_default(),
        }
    }

    fn merchandise(item: MarketItem) -> Self {
        let destination = item
            .market_url
            .as_deref()
            .and_then(secure_web_url)
            .or_else(|| item.url.as_deref().and_then(secure_web_url))
            .map(HomeDestination::Browser);
        let photos = if let Some(url) = item.thumb_photo.filter(|url| !url.is_empty()) {
            vec![ArtistPhoto { url, width: 0 }]
        } else {
            item.thumb.unwrap_or_default()
        };
        Self {
            kind: HomeShelfKind::Merch,
            id: format!("{}_{}", item.owner_id, item.id),
            title: item.title.unwrap_or_else(|| "Товар".into()),
            subtitle: item
                .price
                .and_then(MarketPrice::formatted)
                .unwrap_or_else(|| "Цена не указана".into()),
            description: item.description.unwrap_or_default(),
            destination,
            buttons: Vec::new(),
            concert: None,
            merch: Some(MerchDetails {
                owner: item.owner_id,
                product: item.id,
                available: item.availability.unwrap_or_default() == 0,
                favorite: item.is_favorite,
            }),
            photos,
        }
    }

    fn community(group: CatalogCommunity) -> Self {
        let screen_name = group.screen_name.filter(|name| {
            name.bytes().any(|ch| ch.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'.' | b'-'))
        });
        let destination = (group.id > 0)
            .then(|| {
                let slug = screen_name.unwrap_or_else(|| format!("club{}", group.id));
                secure_web_url(&format!("https://vk.ru/{slug}")).map(HomeDestination::Browser)
            })
            .flatten();
        Self {
            kind: HomeShelfKind::Community,
            id: group.id.to_string(),
            title: group.name,
            subtitle: group
                .members_count
                .map_or_else(String::new, |count| format!("{count} подписчиков")),
            description: String::new(),
            destination,
            buttons: Vec::new(),
            concert: None,
            merch: None,
            photos: [(group.photo_200, 200), (group.photo_100, 100)]
                .into_iter()
                .filter_map(|(url, width)| Some(ArtistPhoto { url: url?, width }))
                .collect(),
        }
    }

    fn music_owner(owner: CatalogMusicOwner) -> Self {
        Self {
            kind: HomeShelfKind::MusicOwner,
            id: owner.id,
            title: owner.title.unwrap_or_default(),
            subtitle: owner.subtitle.unwrap_or_default(),
            description: String::new(),
            destination: owner
                .url
                .as_deref()
                .and_then(secure_web_url)
                .map(HomeDestination::Browser),
            buttons: Vec::new(),
            concert: None,
            merch: None,
            photos: owner.image.unwrap_or_default(),
        }
    }

    fn suggestion(suggestion: CatalogSuggestion) -> Option<Self> {
        let title = suggestion.title.trim().to_owned();
        if title.is_empty() {
            return None;
        }
        let context = suggestion.context.filter(|context| !context.is_empty());
        Some(Self {
            kind: HomeShelfKind::Suggestions,
            id: suggestion
                .id
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("{title}\0{}", context.as_deref().unwrap_or_default())),
            destination: Some(HomeDestination::SearchSuggestion {
                query: title.clone(),
                context,
            }),
            title,
            subtitle: suggestion.subtitle.unwrap_or_default(),
            description: String::new(),
            buttons: Vec::new(),
            concert: None,
            merch: None,
            photos: Vec::new(),
        })
    }

    fn placeholder(placeholder: CatalogPlaceholder) -> Option<Self> {
        let text = placeholder
            .text
            .filter(|text| !text.trim().is_empty())
            .or(placeholder.title.filter(|title| !title.trim().is_empty()))?;
        Some(Self {
            kind: HomeShelfKind::Placeholder,
            id: placeholder.id,
            title: text,
            subtitle: String::new(),
            description: String::new(),
            destination: None,
            buttons: Vec::new(),
            concert: None,
            merch: None,
            photos: Vec::new(),
        })
    }

    fn video(video: CatalogVideo) -> Self {
        let photos = video
            .image
            .filter(|photos| photos.iter().any(|photo| !photo.url.is_empty()))
            .or(video.first_frame)
            .unwrap_or_default();
        Self {
            kind: HomeShelfKind::Videos,
            id: format!("{}_{}", video.owner_id, video.id),
            title: video.title.unwrap_or_else(|| "Видео".into()),
            subtitle: video
                .main_artists
                .unwrap_or_default()
                .into_iter()
                .filter_map(|artist| artist.name.filter(|name| !name.trim().is_empty()))
                .collect::<Vec<_>>()
                .join(", "),
            description: video
                .genres
                .unwrap_or_default()
                .into_iter()
                .find_map(|genre| genre.name.filter(|name| !name.trim().is_empty()))
                .unwrap_or_default(),
            destination: video
                .player
                .as_deref()
                .and_then(secure_web_url)
                .map(HomeDestination::Browser),
            buttons: Vec::new(),
            concert: None,
            merch: None,
            photos,
        }
    }
}

fn concert_date(raw: Option<&str>) -> (String, String) {
    use chrono::{Datelike, NaiveDate};
    const MONTHS: [(&str, &str); 12] = [
        ("января", "ЯНВ"),
        ("февраля", "ФЕВ"),
        ("марта", "МАР"),
        ("апреля", "АПР"),
        ("мая", "МАЙ"),
        ("июня", "ИЮН"),
        ("июля", "ИЮЛ"),
        ("августа", "АВГ"),
        ("сентября", "СЕН"),
        ("октября", "ОКТ"),
        ("ноября", "НОЯ"),
        ("декабря", "ДЕК"),
    ];
    let date = raw.and_then(|raw| {
        let raw = raw.trim();
        // Take the calendar date at the venue, regardless of the listener's time zone.
        let date = raw.split(['T', ' ']).next()?;
        NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
    });
    let Some(date) = date else {
        return ("Дата не указана".into(), String::new());
    };
    let (month, badge) = MONTHS[date.month0() as usize];
    (
        format!("{} {month} {}", date.day(), date.year()),
        format!("{}\n{badge}", date.day()),
    )
}

fn secure_web_url(raw: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url)
}

fn home_destination(raw: &str, kind: Option<&str>) -> Option<HomeDestination> {
    let url = secure_web_url(raw)?;
    if matches!(
        url.host_str(),
        Some("vk.ru" | "vk.com" | "m.vk.ru" | "m.vk.com")
    ) {
        let mut segments = url.path_segments()?.filter(|part| !part.is_empty());
        let first = segments.next().unwrap_or_default();
        let last = segments.next_back().unwrap_or(first);
        if kind == Some("artist") && !last.is_empty() {
            return Some(HomeDestination::Artist(last.into()));
        }
        if url.path().contains("/album/") || url.path().contains("/playlist/") {
            let mut ids = last.splitn(3, '_');
            if let (Some(owner), Some(id)) = (
                ids.next().and_then(|id| id.parse().ok()),
                ids.next().and_then(|id| id.parse().ok()),
            ) {
                return Some(HomeDestination::Playlist {
                    owner,
                    id,
                    access_key: ids.next().unwrap_or_default().into(),
                });
            }
        }
        if first == "audio" {
            if url
                .query_pairs()
                .any(|(key, value)| key == "catalog" && value == "my_audios")
            {
                return Some(HomeDestination::Library);
            }
            return Some(HomeDestination::CatalogUrl(url.into()));
        }
    }
    Some(HomeDestination::Browser(url))
}

pub type MixOptions = BTreeMap<String, Vec<String>>;

#[derive(Deserialize)]
pub struct MixSettings {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub mix_categories: Vec<MixCategory>,
}

#[derive(Deserialize)]
pub struct MixCategory {
    pub id: String,
    pub title: String,
    #[serde(default, deserialize_with = "null_default")]
    pub options: Vec<MixOption>,
}

#[derive(Deserialize)]
pub struct MixOption {
    pub id: String,
    pub title: String,
    #[serde(default, deserialize_with = "vk_flag")]
    pub selected: bool,
}

impl HomeShelfKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tracks | Self::TracksFull => "Треки",
            Self::Collections => "Плейлисты и альбомы",
            Self::Artists => "Исполнители",
            Self::Links => "Разделы",
            Self::Banners => "Подборки",
            Self::Concerts | Self::ConcertList => "Концерты",
            Self::Merch | Self::MerchDouble => "Мерч",
            Self::Videos | Self::VideoList => "Видео",
            Self::Texts
            | Self::Buttons
            | Self::Title
            | Self::Separator
            | Self::ArtistBanner
            | Self::CuratorBanner
            | Self::Community
            | Self::MusicOwner
            | Self::Suggestions
            | Self::SuggestionList
            | Self::Placeholder => "",
        }
    }
}

#[derive(Clone, Deserialize)]
pub struct Artist {
    #[serde(default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    photo: Option<Vec<ArtistPhoto>>,
}

#[derive(Clone, Deserialize)]
struct ArtistPhoto {
    url: String,
    #[serde(default)]
    width: u32,
}

fn artist_search_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('ё', "е")
}

fn artists_from_search_tracks<'a>(
    tracks: &'a [Track],
    query_key: &'a str,
) -> impl Iterator<Item = &'a Artist> {
    tracks
        .iter()
        .flat_map(Track::artists)
        .map(|(artist, _)| artist)
        .filter(move |artist| artist_search_key(&artist.name).contains(query_key))
}

impl Artist {
    pub fn from_id(id: String, name: String) -> Self {
        Self {
            id,
            name,
            photo: None,
        }
    }

    pub fn cover_url(&self, size: u32) -> Option<&str> {
        choose_photo(self.photo.as_deref()?, size)
    }
}

fn choose_photo(photos: &[ArtistPhoto], size: u32) -> Option<&str> {
    photos
        .iter()
        .filter(|photo| !photo.url.is_empty())
        .min_by_key(|photo| (photo.width < size, photo.width.abs_diff(size)))
        .map(|photo| photo.url.as_str())
}

#[derive(Deserialize)]
struct CatalogReply {
    catalog: Option<Catalog>,
    section: Option<CatalogSection>,
    playlists: Option<Vec<Value>>,
    artists: Option<Vec<Value>>,
    audios: Option<Vec<Value>>,
    catalog_banners: Option<Vec<Value>>,
    links: Option<Vec<Value>>,
    texts: Option<Vec<Value>>,
    curators: Option<Vec<Value>>,
    concerts: Option<Vec<Value>>,
    market_items: Option<Vec<Value>>,
    groups: Option<Vec<Value>>,
    music_owners: Option<Vec<Value>>,
    suggestions: Option<Vec<Value>>,
    placeholders: Option<Vec<Value>>,
    videos: Option<Vec<Value>>,
    artist_videos: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct Catalog {
    default_section: Option<String>,
    sections: Option<Vec<CatalogSection>>,
}

#[derive(Deserialize)]
struct CatalogSection {
    id: String,
    title: Option<String>,
    blocks: Option<Vec<CatalogBlock>>,
    next_from: Option<String>,
}

#[derive(Deserialize)]
struct CatalogBlock {
    id: Option<String>,
    data_type: Option<String>,
    playlists_ids: Option<Vec<String>>,
    artists_ids: Option<Vec<String>>,
    audios_ids: Option<Vec<String>>,
    catalog_banner_ids: Option<Vec<i64>>,
    links_ids: Option<Vec<String>>,
    text_ids: Option<Vec<String>>,
    curators_ids: Option<Vec<i64>>,
    curators: Option<Vec<Value>>,
    concerts_ids: Option<Vec<String>>,
    concerts: Option<Vec<Value>>,
    market_item_ids: Option<Vec<String>>,
    market_items: Option<Vec<Value>>,
    group_ids: Option<Vec<i64>>,
    group_items: Option<Vec<Value>>,
    groups: Option<Vec<Value>>,
    music_owners_ids: Option<Vec<String>>,
    music_owners: Option<Vec<Value>>,
    suggestions_ids: Option<Vec<String>>,
    placeholder_ids: Option<Vec<String>>,
    videos_ids: Option<Vec<String>>,
    artist_videos_ids: Option<Vec<String>>,
    videos: Option<Vec<Value>>,
    artist_videos: Option<Vec<Value>>,
    actions: Option<Vec<HomeButton>>,
    buttons: Option<Vec<HomeButton>>,
    next_from: Option<String>,
    layout: Option<CatalogLayout>,
}

impl CatalogBlock {
    fn search_ids(&self, view: CatalogView) -> &[String] {
        let data_type = self.data_type.as_deref().unwrap_or_default();
        let layout = self
            .layout
            .as_ref()
            .and_then(|layout| layout.name.as_deref());
        match view {
            CatalogView::Collections
                if matches!(data_type, "" | "music_playlists")
                    && !matches!(layout, Some("recomms_slider" | "music_chart_large_slider")) =>
            {
                self.playlists_ids.as_deref().unwrap_or_default()
            }
            CatalogView::Artists
                if matches!(data_type, "" | "artist" | "artists" | "music_artists") =>
            {
                self.artists_ids.as_deref().unwrap_or_default()
            }
            _ => &[],
        }
    }
}

#[derive(Deserialize)]
struct CatalogLayout {
    title: Option<String>,
    name: Option<String>,
    subtitle: Option<String>,
}

/// Текстовый блок каталога: `MusicX.Core/Models/Text.cs`.
#[derive(Deserialize)]
struct CatalogText {
    id: String,
    text: Option<String>,
}

impl CatalogReply {
    fn into_page(self, view: CatalogView, requested_section: Option<&str>) -> CatalogPage {
        let (want_playlists, want_artists, want_tracks) = match view {
            CatalogView::Collections => (true, false, false),
            CatalogView::Artists => (false, true, false),
            CatalogView::ArtistPage => (true, true, true),
            CatalogView::ArtistTracks => (false, false, true),
            CatalogView::Home | CatalogView::SearchLanding => (true, true, true),
        };
        let mut next = Vec::new();
        let mut playlist_ids = Vec::new();
        let mut artist_ids = Vec::new();
        let mut track_ids = Vec::new();
        let mut shelves = Vec::new();
        let mut block_entries: Vec<HomeEntry> = Vec::new();
        let scoped_search = matches!(view, CatalogView::Collections | CatalogView::Artists);
        let has_blocks = self
            .section
            .as_ref()
            .and_then(|section| section.blocks.as_ref())
            .is_some_and(|blocks| !blocks.is_empty());
        let all_artists: Vec<Artist> = self
            .artists
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        let texts: Vec<CatalogText> = self
            .texts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        let curators: Vec<Curator> = self
            .curators
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        let mut concerts: Vec<HomeEntry> = self
            .concerts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .map(HomeEntry::concert)
            .collect();
        let mut merch: Vec<HomeEntry> = self
            .market_items
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .map(HomeEntry::merchandise)
            .collect();
        let mut profiles: Vec<HomeEntry> = self
            .groups
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .map(HomeEntry::community)
            .chain(
                self.music_owners
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|row| serde_json::from_value(row).ok())
                    .map(HomeEntry::music_owner),
            )
            .collect();
        let suggestions: Vec<HomeEntry> = self
            .suggestions
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .filter_map(HomeEntry::suggestion)
            .collect();
        let placeholders: Vec<HomeEntry> = self
            .placeholders
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .filter_map(HomeEntry::placeholder)
            .collect();
        let mut videos: Vec<HomeEntry> = self
            .videos
            .unwrap_or_default()
            .into_iter()
            .chain(self.artist_videos.unwrap_or_default())
            .filter_map(|row| serde_json::from_value(row).ok())
            .map(HomeEntry::video)
            .collect();
        if let Some(section) = self.section {
            for block in section.blocks.unwrap_or_default() {
                let is_search_hit = scoped_search && !block.search_ids(view).is_empty();
                let data_type = block.data_type.as_deref().unwrap_or_default().to_owned();
                let layout_name = block
                    .layout
                    .as_ref()
                    .and_then(|layout| layout.name.as_deref())
                    .unwrap_or_default()
                    .to_owned();
                let layout_title = block
                    .layout
                    .as_ref()
                    .and_then(|layout| layout.title.clone())
                    .unwrap_or_default();
                let block_id = block.id.clone().unwrap_or_default();
                let playlists = block.playlists_ids.unwrap_or_default();
                let artists = block.artists_ids.unwrap_or_default();
                let tracks = block.audios_ids.unwrap_or_default();
                let links = block.links_ids.unwrap_or_default();
                let banners = block
                    .catalog_banner_ids
                    .unwrap_or_default()
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>();
                let mut concert_ids = block.concerts_ids.unwrap_or_default();
                let mut merch_ids = block.market_item_ids.unwrap_or_default();
                let mut video_ids: Vec<_> = block
                    .videos_ids
                    .unwrap_or_default()
                    .into_iter()
                    .chain(block.artist_videos_ids.unwrap_or_default())
                    .collect();
                let suggestion_block =
                    data_type == "search_suggestions" || data_type == "search_suggestions_list";
                let mut suggestion_ids = block.suggestions_ids.unwrap_or_default();
                if suggestion_block && suggestion_ids.is_empty() {
                    suggestion_ids.extend(suggestions.iter().map(|item| item.id.clone()));
                }
                if view.has_shelves() {
                    for video in block
                        .videos
                        .unwrap_or_default()
                        .into_iter()
                        .chain(block.artist_videos.unwrap_or_default())
                        .filter_map(|row| serde_json::from_value(row).ok())
                        .map(HomeEntry::video)
                    {
                        if !video_ids.contains(&video.id) {
                            video_ids.push(video.id.clone());
                        }
                        videos.push(video);
                    }
                    if matches!(
                        data_type.as_str(),
                        "placeholder" | "placeholder_placeholder_big"
                    ) {
                        let id = block
                            .placeholder_ids
                            .unwrap_or_default()
                            .into_iter()
                            .find(|id| placeholders.iter().any(|entry| entry.id == *id));
                        if let Some(id) = id {
                            shelves.push(HomeShelf {
                                title: layout_title,
                                kind: HomeShelfKind::Placeholder,
                                ids: vec![id],
                            });
                        }
                        continue;
                    }
                    let profile = match (data_type.as_str(), layout_name.as_str()) {
                        ("groups_items", _) | ("groups", "items") => {
                            let ids = block
                                .group_ids
                                .unwrap_or_default()
                                .into_iter()
                                .chain(
                                    block
                                        .group_items
                                        .unwrap_or_default()
                                        .into_iter()
                                        .filter_map(|row| {
                                            serde_json::from_value::<CatalogGroupItem>(row).ok()
                                        })
                                        .map(|item| item.id),
                                )
                                .map(|id| id.to_string())
                                .collect::<Vec<_>>();
                            let embedded = block
                                .groups
                                .unwrap_or_default()
                                .into_iter()
                                .filter_map(|row| serde_json::from_value(row).ok())
                                .map(HomeEntry::community);
                            Some((HomeShelfKind::Community, ids, embedded.collect::<Vec<_>>()))
                        }
                        ("music_owners_owner_cell", _) | ("music_owners", "owner_cell") => {
                            let embedded = block
                                .music_owners
                                .unwrap_or_default()
                                .into_iter()
                                .filter_map(|row| serde_json::from_value(row).ok())
                                .map(HomeEntry::music_owner);
                            Some((
                                HomeShelfKind::MusicOwner,
                                block.music_owners_ids.unwrap_or_default(),
                                embedded.collect::<Vec<_>>(),
                            ))
                        }
                        _ => None,
                    };
                    if let Some((kind, mut ids, embedded)) = profile {
                        ids.extend(embedded.iter().map(|entry| entry.id.clone()));
                        profiles.extend(embedded);
                        if let Some(id) = ids.into_iter().find(|id| {
                            profiles
                                .iter()
                                .any(|entry| entry.kind == kind && entry.id == *id)
                        }) {
                            shelves.push(HomeShelf {
                                title: layout_title,
                                kind,
                                ids: vec![id],
                            });
                            if let (Some(section), Some(start)) = (block.id, block.next_from) {
                                if !section.is_empty() && !start.is_empty() {
                                    next.push(CatalogCursor { section, start });
                                }
                            }
                        }
                        continue;
                    }
                    for item in block
                        .market_items
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|row| serde_json::from_value(row).ok())
                        .map(HomeEntry::merchandise)
                    {
                        if !merch_ids.contains(&item.id) {
                            merch_ids.push(item.id.clone());
                        }
                        merch.push(item);
                    }
                    let embedded = block
                        .concerts
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|row| serde_json::from_value(row).ok())
                        .map(HomeEntry::concert);
                    for concert in embedded {
                        if !concert_ids.contains(&concert.id) {
                            concert_ids.push(concert.id.clone());
                        }
                        concerts.push(concert);
                    }
                    // Диспетчеризация по data_type, как BlockTemplateSelector в SectionView.xaml.cs.
                    match data_type.as_str() {
                        "none" => {
                            if layout_name == "separator" {
                                shelves.push(HomeShelf {
                                    title: String::new(),
                                    kind: HomeShelfKind::Separator,
                                    ids: Vec::new(),
                                });
                            } else if !layout_title.trim().is_empty() {
                                let id = if block_id.is_empty() {
                                    format!("title_{}", shelves.len())
                                } else {
                                    block_id.clone()
                                };
                                let destination = block
                                    .buttons
                                    .iter()
                                    .flatten()
                                    .chain(block.actions.iter().flatten())
                                    .find_map(HomeButton::destination);
                                block_entries.push(HomeEntry {
                                    kind: HomeShelfKind::Title,
                                    id: id.clone(),
                                    title: layout_title.clone(),
                                    subtitle: block
                                        .layout
                                        .as_ref()
                                        .and_then(|layout| layout.subtitle.clone())
                                        .unwrap_or_default(),
                                    description: String::new(),
                                    destination,
                                    buttons: Vec::new(),
                                    concert: None,
                                    merch: None,
                                    photos: Vec::new(),
                                });
                                shelves.push(HomeShelf {
                                    title: String::new(),
                                    kind: HomeShelfKind::Title,
                                    ids: vec![id],
                                });
                            }
                            continue;
                        }
                        "texts" => {
                            for text_id in block.text_ids.unwrap_or_default() {
                                let Some(text) = texts.iter().find(|text| text.id == text_id)
                                else {
                                    continue;
                                };
                                let value = text.text.clone().unwrap_or_default();
                                if value.trim().is_empty() {
                                    continue;
                                }
                                block_entries.push(HomeEntry {
                                    kind: HomeShelfKind::Texts,
                                    id: text_id.clone(),
                                    title: value,
                                    subtitle: String::new(),
                                    description: String::new(),
                                    destination: None,
                                    buttons: Vec::new(),
                                    concert: None,
                                    merch: None,
                                    photos: Vec::new(),
                                });
                                shelves.push(HomeShelf {
                                    title: String::new(),
                                    kind: HomeShelfKind::Texts,
                                    ids: vec![text_id],
                                });
                            }
                            continue;
                        }
                        "action" => {
                            let mut ids = Vec::new();
                            for (index, button) in block
                                .actions
                                .clone()
                                .unwrap_or_default()
                                .into_iter()
                                .enumerate()
                            {
                                let title = button.label();
                                if title.trim().is_empty() {
                                    continue;
                                }
                                let id = format!("{block_id}_{index}");
                                let destination = button.destination();
                                block_entries.push(HomeEntry {
                                    kind: HomeShelfKind::Buttons,
                                    id: id.clone(),
                                    title,
                                    subtitle: String::new(),
                                    description: String::new(),
                                    destination,
                                    buttons: vec![button],
                                    concert: None,
                                    merch: None,
                                    photos: Vec::new(),
                                });
                                ids.push(id);
                            }
                            if !ids.is_empty() {
                                shelves.push(HomeShelf {
                                    title: layout_title.clone(),
                                    kind: HomeShelfKind::Buttons,
                                    ids,
                                });
                            }
                            continue;
                        }
                        // Баннер исполнителя: фото и кнопки из блока, как ArtistBannerBlockControl.
                        "artist" => {
                            let Some(artist) = artists
                                .iter()
                                .find_map(|id| all_artists.iter().find(|artist| &artist.id == id))
                            else {
                                continue;
                            };
                            let buttons = block
                                .actions
                                .clone()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|mut button| {
                                    if button.block_id.as_deref().unwrap_or_default().is_empty()
                                        && !block_id.is_empty()
                                        && button.action.as_ref().is_some_and(|action| {
                                            action.kind.as_deref()
                                                == Some("toggle_artist_subscription")
                                        })
                                    {
                                        button.block_id = Some(block_id.clone());
                                    }
                                    if button.artist_id.as_deref().unwrap_or_default().is_empty() {
                                        button.artist_id = Some(artist.id.clone());
                                    }
                                    button
                                })
                                .collect::<Vec<_>>();
                            block_entries.push(HomeEntry {
                                kind: HomeShelfKind::ArtistBanner,
                                id: artist.id.clone(),
                                title: artist.name.clone(),
                                subtitle: String::new(),
                                description: String::new(),
                                destination: None,
                                buttons,
                                concert: None,
                                merch: None,
                                photos: artist.photo.clone().unwrap_or_default(),
                            });
                            shelves.push(HomeShelf {
                                title: String::new(),
                                kind: HomeShelfKind::ArtistBanner,
                                ids: vec![artist.id.clone()],
                            });
                            continue;
                        }
                        "curator_banner" | "curator"
                            if data_type == "curator_banner" || layout_name == "banner" =>
                        {
                            let embedded = block
                                .curators
                                .unwrap_or_default()
                                .into_iter()
                                .find_map(|row| serde_json::from_value::<Curator>(row).ok());
                            let ids = block.curators_ids.unwrap_or_default();
                            let Some(curator) = ids
                                .iter()
                                .find_map(|id| curators.iter().find(|curator| curator.id == *id))
                                .or(embedded.as_ref())
                            else {
                                continue;
                            };
                            let id = curator.id.to_string();
                            block_entries.push(HomeEntry {
                                kind: HomeShelfKind::CuratorBanner,
                                id: id.clone(),
                                title: curator.name.clone().unwrap_or_default(),
                                subtitle: "Сообщество-куратор".into(),
                                description: String::new(),
                                destination: None,
                                buttons: vec![HomeButton {
                                    section_id: None,
                                    action: Some(HomeAction {
                                        kind: Some("toggle_curator_subscription".into()),
                                        target: None,
                                        url: None,
                                    }),
                                    title: None,
                                    block_id: None,
                                    artist_id: None,
                                    is_following: curator.is_followed,
                                }],
                                concert: None,
                                merch: None,
                                photos: curator.photo.clone().unwrap_or_default(),
                            });
                            shelves.push(HomeShelf {
                                title: String::new(),
                                kind: HomeShelfKind::CuratorBanner,
                                ids: vec![id],
                            });
                            if let (Some(section), Some(start)) = (block.id, block.next_from) {
                                if !section.is_empty() && !start.is_empty() {
                                    next.push(CatalogCursor { section, start });
                                }
                            }
                            continue;
                        }
                        // Блок микса уже отрисован шапкой «Моя волна».
                        "audio_stream_mixes" => continue,
                        _ => {}
                    }
                    let section_heading = matches!(view, CatalogView::ArtistPage)
                        .then(|| shelves.last())
                        .flatten()
                        .filter(|shelf| shelf.kind == HomeShelfKind::Title)
                        .and_then(|shelf| shelf.ids.first())
                        .and_then(|id| {
                            block_entries
                                .iter()
                                .rev()
                                .find(|entry| entry.kind == HomeShelfKind::Title && entry.id == *id)
                        })
                        .map(|entry| entry.title.as_str());
                    let title = layout_title.trim();
                    let track_kind = if data_type == "music_audios" && layout_name.ends_with("list")
                    {
                        HomeShelfKind::TracksFull
                    } else {
                        HomeShelfKind::Tracks
                    };
                    let concert_kind = if layout_name == "list" {
                        HomeShelfKind::ConcertList
                    } else {
                        HomeShelfKind::Concerts
                    };
                    let merch_kind = if layout_name == "double_stacked_list" {
                        HomeShelfKind::MerchDouble
                    } else {
                        HomeShelfKind::Merch
                    };
                    let suggestion_kind =
                        if layout_name == "list" || data_type == "search_suggestions_list" {
                            HomeShelfKind::SuggestionList
                        } else {
                            HomeShelfKind::Suggestions
                        };
                    let video_kind = if layout_name == "list" || data_type == "artist_videos_list" {
                        HomeShelfKind::VideoList
                    } else {
                        HomeShelfKind::Videos
                    };
                    for (kind, ids) in [
                        (track_kind, &tracks),
                        (HomeShelfKind::Collections, &playlists),
                        (HomeShelfKind::Artists, &artists),
                        (HomeShelfKind::Links, &links),
                        (HomeShelfKind::Banners, &banners),
                        (concert_kind, &concert_ids),
                        (merch_kind, &merch_ids),
                        (suggestion_kind, &suggestion_ids),
                        (video_kind, &video_ids),
                    ] {
                        if !ids.is_empty() {
                            shelves.push(HomeShelf {
                                title: match section_heading {
                                    Some(heading) if title.is_empty() || title == heading => "",
                                    _ if title.is_empty() => kind.label(),
                                    _ => title,
                                }
                                .into(),
                                kind,
                                ids: ids.clone(),
                            });
                        }
                    }
                }
                let relevant = if scoped_search {
                    is_search_hit
                } else {
                    (want_playlists && !playlists.is_empty())
                        || (want_artists && !artists.is_empty())
                        || (want_tracks && !tracks.is_empty())
                        || (view.has_shelves() && !concert_ids.is_empty() && layout_name != "list")
                        || (view.has_shelves() && !merch_ids.is_empty())
                        || (view.has_shelves()
                            && (!suggestion_ids.is_empty()
                                || !video_ids.is_empty()
                                || !links.is_empty()
                                || !banners.is_empty()))
                };
                if relevant {
                    if let (Some(id), Some(start)) = (block.id, block.next_from) {
                        if !id.is_empty() && !start.is_empty() {
                            next.push(CatalogCursor { section: id, start });
                        }
                    }
                }
                if !scoped_search || is_search_hit {
                    playlist_ids.extend(playlists);
                    artist_ids.extend(artists);
                }
                track_ids.extend(tracks);
            }
            let include_next = !scoped_search
                || !has_blocks
                || (want_playlists && !playlist_ids.is_empty())
                || (want_artists && !artist_ids.is_empty());
            if let Some(start) = section
                .next_from
                .filter(|start| include_next && !start.is_empty())
            {
                next.push(CatalogCursor {
                    section: requested_section.unwrap_or(&section.id).to_owned(),
                    start,
                });
            }
        }
        if matches!(view, CatalogView::SearchLanding)
            && !suggestions.is_empty()
            && !shelves.iter().any(|shelf| {
                matches!(
                    shelf.kind,
                    HomeShelfKind::Suggestions | HomeShelfKind::SuggestionList
                )
            })
        {
            shelves.push(HomeShelf {
                title: String::new(),
                kind: HomeShelfKind::Suggestions,
                ids: suggestions.iter().map(|item| item.id.clone()).collect(),
            });
        }
        let mut page = CatalogPage {
            rows: catalog_rows(
                self.playlists.filter(|_| {
                    want_playlists && (!scoped_search || !has_blocks || !playlist_ids.is_empty())
                }),
                playlist_ids,
                |row: &Playlist| format!("{}_{}", row.owner_id, row.id),
            ),
            artists: if want_artists && (!scoped_search || !has_blocks || !artist_ids.is_empty()) {
                order_rows(all_artists, artist_ids, |row: &Artist| row.id.clone())
            } else {
                Vec::new()
            },
            tracks: catalog_rows(
                self.audios.filter(|_| want_tracks),
                track_ids,
                Track::full_id,
            ),
            next,
            shelves,
            home_entries: if view.has_shelves() {
                self.catalog_banners
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|row| serde_json::from_value(row).ok())
                    .map(HomeEntry::banner)
                    .chain(
                        self.links
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|row| serde_json::from_value(row).ok())
                            .map(HomeEntry::link),
                    )
                    .chain(block_entries)
                    .chain(concerts)
                    .chain(merch)
                    .chain(profiles)
                    .chain(suggestions)
                    .chain(placeholders)
                    .chain(videos)
                    .collect()
            } else {
                Vec::new()
            },
        };
        if view.has_shelves() && page.shelves.is_empty() {
            for (kind, ids) in [
                (
                    HomeShelfKind::Tracks,
                    page.tracks.iter().map(Track::full_id).collect::<Vec<_>>(),
                ),
                (
                    HomeShelfKind::Collections,
                    page.rows
                        .iter()
                        .map(|row| format!("{}_{}", row.owner_id, row.id))
                        .collect(),
                ),
                (
                    HomeShelfKind::Artists,
                    page.artists.iter().map(|row| row.id.clone()).collect(),
                ),
                (
                    HomeShelfKind::Links,
                    page.home_entries
                        .iter()
                        .filter(|row| row.kind == HomeShelfKind::Links)
                        .map(|row| row.id.clone())
                        .collect(),
                ),
                (
                    HomeShelfKind::Banners,
                    page.home_entries
                        .iter()
                        .filter(|row| row.kind == HomeShelfKind::Banners)
                        .map(|row| row.id.clone())
                        .collect(),
                ),
                (
                    HomeShelfKind::Concerts,
                    page.home_entries
                        .iter()
                        .filter(|row| row.kind == HomeShelfKind::Concerts)
                        .map(|row| row.id.clone())
                        .collect(),
                ),
                (
                    HomeShelfKind::Merch,
                    page.home_entries
                        .iter()
                        .filter(|row| row.kind == HomeShelfKind::Merch)
                        .map(|row| row.id.clone())
                        .collect(),
                ),
                (
                    HomeShelfKind::Videos,
                    page.home_entries
                        .iter()
                        .filter(|row| row.kind == HomeShelfKind::Videos)
                        .map(|row| row.id.clone())
                        .collect(),
                ),
            ] {
                if !ids.is_empty() {
                    page.shelves.push(HomeShelf {
                        title: kind.label().into(),
                        kind,
                        ids,
                    });
                }
            }
        }
        page
    }
}

fn catalog_rows<T: DeserializeOwned>(
    values: Option<Vec<Value>>,
    order: Vec<String>,
    key: impl Fn(&T) -> String,
) -> Vec<T> {
    let rows = values
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect();
    order_rows(rows, order, key)
}

fn order_rows<T>(rows: Vec<T>, order: Vec<String>, key: impl Fn(&T) -> String) -> Vec<T> {
    if order.is_empty() {
        return rows;
    }
    let mut by_id: HashMap<_, _> = rows.into_iter().map(|row| (key(&row), row)).collect();
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

impl CatalogReply {
    fn select_search_section(&mut self, view: CatalogView) -> Option<String> {
        let Some(catalog) = self.catalog.take() else {
            return None;
        };
        let default = catalog.default_section.filter(|id| !id.is_empty());
        let mut sections = catalog.sections.unwrap_or_default();
        if let Some(section) = self.section.take() {
            sections.insert(0, section);
        }
        let matching = sections
            .iter()
            .position(|section| {
                default.as_deref() == Some(&section.id) && search_section_has_hits(section, view)
            })
            .or_else(|| {
                sections
                    .iter()
                    .position(|section| search_section_has_hits(section, view))
            });
        if let Some(index) = matching {
            let section = sections.swap_remove(index);
            let id = (!section.id.is_empty()).then(|| section.id.clone());
            self.section = Some(section);
            return id;
        }
        self.section = sections
            .into_iter()
            .find(|section| default.as_ref().is_none_or(|id| id == &section.id));
        default
    }

    fn default_section(&mut self) -> Option<String> {
        let catalog = self.catalog.take()?;
        let default = catalog.default_section.filter(|id| !id.is_empty());
        if default.is_none() && self.section.is_none() {
            self.section = catalog
                .sections
                .and_then(|sections| sections.into_iter().next());
        };
        default
    }
}

fn search_section_has_hits(section: &CatalogSection, view: CatalogView) -> bool {
    section.blocks.as_ref().is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| !block.search_ids(view).is_empty())
    })
}

pub struct PlaylistDraft {
    pub title: String,
    pub description: String,
    pub hidden: bool,
}

impl PlaylistDraft {
    fn form(
        self,
        owner: i64,
        playlist: Option<i64>,
        audio_ids: &[String],
    ) -> Vec<(&'static str, String)> {
        let mut form = vec![
            ("owner_id", owner.to_string()),
            ("title", self.title),
            ("description", self.description),
            ("no_discover", if self.hidden { "1" } else { "0" }.into()),
        ];
        if let Some(id) = playlist {
            form.push(("playlist_id", id.to_string()));
        } else if !audio_ids.is_empty() {
            form.push(("audio_ids", audio_ids.join(",")));
        }
        form
    }
}

#[derive(Clone)]
pub struct Conversation {
    pub peer: i64,
    pub title: String,
}

#[derive(Deserialize)]
struct ConversationsReply {
    count: u64,
    items: Vec<ConversationItem>,
    #[serde(default)]
    profiles: Vec<Profile>,
    #[serde(default)]
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct ConversationItem {
    conversation: ConversationData,
}

#[derive(Deserialize)]
struct ConversationData {
    peer: Peer,
    chat_settings: Option<ChatSettings>,
}

#[derive(Deserialize)]
struct Peer {
    id: i64,
}

#[derive(Deserialize)]
struct ChatSettings {
    title: String,
}

#[derive(Deserialize)]
struct Group {
    id: i64,
    name: String,
}

impl ConversationsReply {
    fn into_page(self) -> Page<Conversation> {
        let names: std::collections::HashMap<_, _> = self
            .profiles
            .iter()
            .map(|profile| (profile.id, profile.name()))
            .chain(self.groups.into_iter().map(|group| (-group.id, group.name)))
            .collect();
        let items = self
            .items
            .into_iter()
            .map(|item| {
                let peer = item.conversation.peer.id;
                let title = item
                    .conversation
                    .chat_settings
                    .map(|chat| chat.title)
                    .or_else(|| names.get(&peer).cloned())
                    .unwrap_or_else(|| format!("Диалог {peer}"));
                Conversation { peer, title }
            })
            .collect();
        Page {
            count: self.count,
            items,
        }
    }
}

pub struct AudioAttachments {
    pub tracks: Vec<Track>,
    pub next: Option<String>,
}

/// Минимальная длительность слога из `LyricsPage.MinSyllableDurationMs`.
pub const MIN_SYLLABLE_MS: u64 = 120;
/// Длительность строки по умолчанию из `LyricsPage.DefaultLineDurationMs`.
const DEFAULT_LINE_MS: u64 = 5000;

#[derive(Clone)]
pub struct LyricSyllable {
    pub text: String,
    pub begin: u64,
    pub end: u64,
}

#[derive(Clone, Deserialize)]
pub struct TimedLine {
    pub begin: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub end: u64,
    line: String,
    #[serde(skip)]
    pub syllables: Vec<LyricSyllable>,
    /// Тайминги слов пришли готовыми из расширенного LRC: звук их не уточняет.
    #[serde(skip)]
    pub exact_words: bool,
}

impl TimedLine {
    /// Собирает строку из готовых данных: используется в тестах выравнивания.
    #[cfg(test)]
    pub fn new(begin: u64, end: u64, text: &str) -> Self {
        Self::from_text(text, begin, end)
    }

    /// Создаёт строку с заданными границами: нужно для генерации таймингов
    /// у текста, который пришёл без синхронизации.
    pub fn from_text(text: &str, begin: u64, end: u64) -> Self {
        let mut line = Self {
            begin,
            end,
            line: text.into(),
            syllables: Vec::new(),
            exact_words: false,
        };
        line.set_span(begin, end);
        line
    }

    /// Пересобирает строку после выравнивания по звуку.
    pub fn set_span(&mut self, begin: u64, end: u64) {
        self.begin = begin;
        self.end = end.max(begin.saturating_add(MIN_SYLLABLE_MS));
        if self.exact_words {
            // Готовые пословные тайминги не пересчитываем, только растягиваем
            // границу строки под последнее известное слово.
            if let Some(last) = self.syllables.last() {
                self.end = self.end.max(last.end);
            }
            return;
        }
        self.syllables = build_word_syllables(&self.line, self.begin, self.end);
    }
}

/// Порт `LyricsPage.SplitIntoSegments`: слова вместе с завершающим пробелом.
fn split_into_segments(text: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if ch.is_whitespace() {
            segments.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// Порт `LyricsPage.BuildWordSyllables`: длительность строки делится между
/// словами пропорционально числу символов, каждый слог не короче 120 мс.
fn build_word_syllables(text: &str, start: u64, end: u64) -> Vec<LyricSyllable> {
    if text.is_empty() {
        return vec![LyricSyllable {
            text: " ".into(),
            begin: start,
            end,
        }];
    }
    let segments = split_into_segments(text);
    let total = segments
        .iter()
        .map(|segment| segment.chars().count())
        .sum::<usize>()
        .max(1);
    let duration = end.saturating_sub(start).max(MIN_SYLLABLE_MS);
    let mut cursor = start as f64;
    let mut syllables = Vec::with_capacity(segments.len());
    for segment in segments {
        let span = duration as f64 * (segment.chars().count() as f64 / total as f64);
        let begin = cursor.round_ties_even() as u64;
        cursor += span;
        let mut end = cursor.round_ties_even() as u64;
        if end <= begin {
            end = begin.saturating_add(MIN_SYLLABLE_MS);
        }
        syllables.push(LyricSyllable {
            text: segment,
            begin,
            end,
        });
    }
    syllables
}

/// Время метки LRC `mm:ss.xx` в миллисекундах.
fn lrc_time(marker: &str) -> Option<u64> {
    let (minutes, seconds) = marker.split_once(':')?;
    let minutes: u64 = minutes.trim().parse().ok()?;
    let seconds: f64 = seconds.trim().parse().ok()?;
    if !(0.0..60.0).contains(&seconds) {
        return None;
    }
    Some(
        minutes
            .saturating_mul(60_000)
            .saturating_add((seconds * 1000.0).round() as u64),
    )
}

/// Разбирает расширенный LRC: `<mm:ss.xx>` перед каждым словом. Готовые
/// тайминги слов точнее любого анализа звука, поэтому их только читаем.
fn word_tags(line: &str, line_start: u64) -> (String, Vec<LyricSyllable>) {
    let line = line.trim();
    let mut marks: Vec<(usize, usize, u64)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = line[cursor..].find('<') {
        let start = cursor + relative;
        let Some(relative_end) = line[start..].find('>') else {
            break;
        };
        let end = start + relative_end;
        if let Some(time) = lrc_time(&line[start + 1..end]) {
            marks.push((start, end + 1, time));
        }
        cursor = end + 1;
    }
    let Some(&(first_mark, _, first_time)) = marks.first() else {
        return (line.to_owned(), Vec::new());
    };
    let prefix = &line[..first_mark];
    let mut plain = prefix.to_owned();
    let mut words = Vec::with_capacity(marks.len() + usize::from(!prefix.is_empty()));
    if !prefix.trim().is_empty() {
        words.push(LyricSyllable {
            text: prefix.to_owned(),
            begin: line_start,
            end: first_time,
        });
    }
    for (index, &(_, text_start, time)) in marks.iter().enumerate() {
        let text_end = marks
            .get(index + 1)
            .map_or(line.len(), |&(next, _, _)| next);
        let text = &line[text_start.min(text_end)..text_end];
        plain.push_str(text);
        if text.trim().is_empty() {
            if let Some(previous) = words.last_mut() {
                previous.text.push_str(text);
            }
            continue;
        }
        let end = marks
            .get(index + 1)
            .map_or(0, |&(_, _, next_time)| next_time);
        words.push(LyricSyllable {
            text: text.to_owned(),
            begin: time,
            end,
        });
    }
    if let Some(last) = words.last_mut() {
        last.text = last.text.trim_end().to_owned();
    }
    (plain.trim().to_owned(), words)
}

/// Качество синхронизации текста: точные тайминги слов лучше строковых,
/// строковые лучше обычного текста. По этой оценке «Авто» выбирает источник.
fn sync_rank(lyrics: Option<&Lyrics>) -> u8 {
    let Some(lyrics) = lyrics else {
        return 0;
    };
    if lyrics.timed.iter().any(|line| line.exact_words) {
        3
    } else if !lyrics.timed.is_empty() {
        2
    } else if !lyrics.text.is_empty() {
        1
    } else {
        0
    }
}

#[derive(Default)]
pub struct Lyrics {
    pub text: Vec<String>,
    pub timed: Vec<TimedLine>,
    pub source: &'static str,
}

impl Lyrics {
    fn parse(result: Value) -> Self {
        let mut timed = result
            .pointer("/lyrics/timestamps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|value| serde_json::from_value::<TimedLine>(value.clone()).ok())
            .collect::<Vec<_>>();
        timed.sort_by_key(|line| line.begin);
        let text = if timed.is_empty() {
            if let Some(text) = result.get("text").and_then(Value::as_str) {
                text.lines().map(str::to_owned).collect()
            } else {
                result
                    .pointer("/lyrics/text")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }
        } else {
            timed.iter().map(|line| line.line.clone()).collect()
        };
        Self {
            text,
            timed,
            source: "VK",
        }
    }

    fn from_lrc(text: &str) -> Self {
        let mut timed = Vec::new();
        for raw in text.lines() {
            let mut line = raw.trim();
            let mut starts = Vec::new();
            while let Some((marker, rest)) =
                line.strip_prefix('[').and_then(|text| text.split_once(']'))
            {
                let Some(time) = lrc_time(marker) else { break };
                starts.push(time);
                line = rest;
            }
            if starts.is_empty() || line.trim().is_empty() {
                continue;
            }
            let (plain, words) = word_tags(line, starts[0]);
            if plain.is_empty() {
                continue;
            }
            for begin in starts {
                timed.push(TimedLine {
                    begin,
                    end: 0,
                    line: plain.clone(),
                    syllables: words.clone(),
                    exact_words: !words.is_empty(),
                });
            }
        }
        timed.sort_by_key(|line| line.begin);
        Self {
            text: timed.iter().map(|line| line.line.clone()).collect(),
            timed,
            source: "LRCLib",
        }
    }

    fn plain(text: &str, source: &'static str) -> Self {
        Self {
            text: text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect(),
            timed: vec![],
            source,
        }
    }

    fn fill_line_ends(&mut self, duration: u32) {
        for index in 0..self.timed.len() {
            let start = self.timed[index].begin;
            if self.timed[index].end <= start {
                self.timed[index].end = self
                    .timed
                    .get(index + 1)
                    .map(|line| line.begin)
                    .filter(|&next| next > start)
                    .or_else(|| {
                        (u64::from(duration) * 1000 > start).then_some(u64::from(duration) * 1000)
                    })
                    .unwrap_or_else(|| start.saturating_add(DEFAULT_LINE_MS));
            }
            // CreateTimedLine: конец строки не раньше start + 120 мс, затем слоги.
            let mut end = self.timed[index]
                .end
                .max(start.saturating_add(MIN_SYLLABLE_MS));
            if self.timed[index].exact_words {
                if let Some(last) = self.timed[index].syllables.last_mut() {
                    if last.end <= last.begin {
                        last.end = end;
                    }
                    end = end.max(last.end);
                }
                self.timed[index].end = end;
                continue;
            }
            self.timed[index].end = end;
            self.timed[index].syllables = build_word_syllables(&self.timed[index].line, start, end);
        }
    }
}

/// Порог паузы, после которой следующая строка подсказывает о начале пения.
pub const PAUSE_HINT_MS: u64 = 700;

/// Индекс следующей строки и доля пройденной паузы (0..1), если перед ней
/// идёт тишина не короче [`PAUSE_HINT_MS`]. Точки паузы съезжаются ровно к
/// моменту, когда строка должна начаться.
pub fn pause_hint(lyrics: &[TimedLine], position: u64) -> Option<(usize, f32)> {
    let next = lyrics.partition_point(|line| line.begin <= position);
    let line = lyrics.get(next)?;
    let gap_start = next.checked_sub(1).map_or(0, |index| lyrics[index].end);
    let gap = line.begin.saturating_sub(gap_start);
    if position < gap_start || gap < PAUSE_HINT_MS {
        return None;
    }
    let passed = position.saturating_sub(gap_start);
    Some((next, (passed as f32 / gap as f32).clamp(0.0, 1.0)))
}

#[derive(Clone, Deserialize)]
pub struct Album {
    pub id: Option<i64>,
    pub owner_id: Option<i64>,
    pub title: Option<String>,
    pub access_key: Option<String>,
    pub thumb: Option<Photo>,
}

impl Album {
    pub fn playlist(&self) -> Option<Playlist> {
        Some(Playlist {
            id: self.id?,
            owner_id: self.owner_id?,
            title: self.title.clone().unwrap_or_else(|| "Альбом".into()),
            description: String::new(),
            count: 0,
            access_key: self.access_key.clone().unwrap_or_default(),
            photo: self.thumb.clone(),
            thumbs: Vec::new(),
            subtitle: None,
            year: None,
            original: None,
            permissions: None,
            no_discover: false,
        })
    }
}

#[derive(Clone, Deserialize)]
pub struct Photo {
    photo_135: Option<String>,
    photo_270: Option<String>,
    photo_300: Option<String>,
    photo_600: Option<String>,
    photo_1200: Option<String>,
    photo_68: Option<String>,
    photo_34: Option<String>,
}

impl Photo {
    pub fn url(&self) -> Option<&str> {
        [
            self.photo_270.as_deref(),
            self.photo_135.as_deref(),
            self.photo_300.as_deref(),
            self.photo_600.as_deref(),
            self.photo_1200.as_deref(),
            self.photo_68.as_deref(),
            self.photo_34.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|url| !url.is_empty())
    }

    fn thumbnail_url(&self) -> Option<&str> {
        self.photo_68
            .as_deref()
            .filter(|url| !url.is_empty())
            .or_else(|| self.url())
    }
}

pub struct Cover {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply<T> {
    Error { error: ApiError },
    Success { response: T },
}

#[derive(Debug, Deserialize)]
pub(crate) struct ApiError {
    error_code: i32,
    error_msg: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VK {}: {}", self.error_code, self.error_msg)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub(crate) fn transient(&self) -> bool {
        matches!(self.error_code, 6 | 10)
    }
}

#[derive(Deserialize)]
pub struct Page<T> {
    pub count: u64,
    pub items: Vec<T>,
}

#[derive(Clone)]
pub struct Vk {
    client: Client,
    token: Arc<Mutex<String>>,
    /// Аккаунт сессии: продление токена проверяет, что VK вернул того же пользователя.
    user_id: Arc<Mutex<Option<i64>>>,
    /// Cookies QR-сессии, которыми продлевается токен.
    web_session: Arc<Mutex<Option<String>>>,
    /// Одновременные запросы не должны продлевать токен дважды.
    refresh: Arc<Mutex<()>>,
    persist_session: Arc<Mutex<bool>>,
    catalog_device: Option<String>,
}

impl Vk {
    pub fn token(&self) -> String {
        self.token
            .lock()
            .map(|token| token.clone())
            .unwrap_or_default()
    }

    pub fn set_user_id(&mut self, user_id: i64) {
        if let Ok(mut current) = self.user_id.lock() {
            *current = Some(user_id);
        }
    }

    pub fn set_web_session(&mut self, web_session: Option<String>) {
        if let Ok(mut current) = self.web_session.lock() {
            *current = web_session;
        }
    }

    pub fn new(token: String) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 8 && attempt.url().scheme() == "https" {
                    attempt.follow()
                } else {
                    attempt.error("unsafe redirect")
                }
            }))
            .user_agent(concat!("Snail X/", env!("CARGO_PKG_VERSION"), " (Windows)"))
            .build()
            .context("Не удалось создать сетевой клиент")?;
        Ok(Self {
            client,
            token: Arc::new(Mutex::new(token)),
            user_id: Arc::new(Mutex::new(None)),
            web_session: Arc::new(Mutex::new(None)),
            refresh: Arc::new(Mutex::new(())),
            persist_session: Arc::new(Mutex::new(false)),
            catalog_device: None,
        })
    }

    pub fn set_catalog_device(&mut self, device: Option<String>) {
        self.catalog_device = device;
    }

    pub fn remember_session(&self, name: &str) -> Result<()> {
        let mut enabled = self
            .persist_session
            .lock()
            .map_err(|_| anyhow::anyhow!("Сессия недоступна"))?;
        *enabled = true;
        self.write_session(Some(name))
    }

    pub fn stop_remembering_session(&self) {
        if let Ok(mut enabled) = self.persist_session.lock() {
            *enabled = false;
        }
    }

    fn write_session(&self, name: Option<&str>) -> Result<()> {
        let user_id = self
            .user_id
            .lock()
            .ok()
            .and_then(|id| *id)
            .context("Нет подтверждённого аккаунта")?;
        let web_session = self
            .web_session
            .lock()
            .ok()
            .and_then(|snapshot| snapshot.clone());
        session::save(
            session::SavedSession {
                token: self.token(),
                user_id: Some(user_id),
                web_session,
            },
            name,
        )
    }

    fn catalog_call(&self, method: &str, mut params: Vec<(&str, String)>) -> Result<CatalogReply> {
        params.push(("extended", "1".into()));
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        self.call(method, &params)
    }

    pub fn search_landing(&self) -> Result<CatalogPage> {
        let mut reply =
            self.catalog_call("catalog.getAudioSearch", vec![("need_blocks", "1".into())])?;
        let mut default = None;
        if let Some(catalog) = reply.catalog.take() {
            default = catalog.default_section.filter(|id| !id.is_empty());
            if reply.section.is_none() {
                reply.section = catalog
                    .sections
                    .and_then(|sections| sections.into_iter().next());
            }
        }
        let page = reply.into_page(CatalogView::SearchLanding, None);
        if page.shelves.is_empty() {
            if let Some(section) = default {
                return self.catalog_section(&section, None, CatalogView::SearchLanding);
            }
        }
        Ok(page)
    }

    pub fn search_suggestion(&self, query: &str, context: Option<&str>) -> Result<CatalogPage> {
        let mut params = vec![("query", query.to_owned())];
        if let Some(context) = context {
            params.push(("context", context.to_owned()));
        }
        let mut reply = self.catalog_call("catalog.getAudioSearch", params)?;
        if let Some(section) = reply.default_section() {
            return self.catalog_section(&section, None, CatalogView::Home);
        }
        Ok(reply.into_page(CatalogView::Home, None))
    }

    pub fn search_catalog(&self, query: &str, view: CatalogView) -> Result<CatalogPage> {
        let result = self.search_catalog_page(query, view);
        if !matches!(view, CatalogView::Artists) {
            return result;
        }
        let query_key = artist_search_key(query);
        let needs_credits = result.as_ref().map_or(true, |page| {
            !page
                .artists
                .iter()
                .any(|artist| artist_search_key(&artist.name) == query_key)
        });
        let mut page = match (needs_credits, result) {
            (false, result) => result?,
            (true, result) => match self.search(query, 0) {
                Ok(tracks) => {
                    let mut page = result.unwrap_or_default();
                    let mut seen: std::collections::HashSet<_> = page
                        .artists
                        .iter()
                        .map(|artist| artist.id.clone())
                        .collect();
                    page.artists.extend(
                        artists_from_search_tracks(&tracks.items, &query_key)
                            .filter(|artist| seen.insert(artist.id.clone()))
                            .cloned(),
                    );
                    page
                }
                Err(error) => result.or(Err(error))?,
            },
        };
        page.artists.sort_by_key(|artist| {
            let name = artist_search_key(&artist.name);
            if name == query_key {
                0
            } else if name.starts_with(&query_key) {
                1
            } else if name.contains(&query_key) {
                2
            } else {
                3
            }
        });
        Ok(page)
    }

    fn search_catalog_page(&self, query: &str, view: CatalogView) -> Result<CatalogPage> {
        let mut reply =
            self.catalog_call("catalog.getAudioSearch", vec![("query", query.to_owned())])?;
        let section = reply.select_search_section(view);
        let has_embedded_section = reply.section.is_some();
        let page = reply.into_page(view, section.as_deref());
        if !has_embedded_section || (page.rows.is_empty() && page.artists.is_empty()) {
            if let Some(section) = section {
                return self.catalog_section(&section, None, view);
            }
        }
        Ok(page)
    }

    pub fn artist_page(&self, artist: &Artist) -> Result<CatalogPage> {
        self.artist_catalog(artist, CatalogView::ArtistPage)
    }

    pub fn artist_tracks(&self, artist: &Artist, block: Option<&str>) -> Result<CatalogPage> {
        if let Some(id) = block {
            self.catalog_section(id, None, CatalogView::ArtistTracks)
        } else {
            self.artist_catalog(artist, CatalogView::ArtistTracks)
        }
    }

    fn artist_catalog(&self, artist: &Artist, view: CatalogView) -> Result<CatalogPage> {
        let mut reply = self.catalog_call(
            "catalog.getAudioArtist",
            vec![("artist_id", artist.id.clone())],
        )?;
        if let Some(section) = reply.default_section() {
            return self.catalog_section(&section, None, view);
        }
        Ok(reply.into_page(view, None))
    }

    pub fn artist_track_block(&self, id: &str) -> Result<CatalogPage> {
        self.catalog_section(id, None, CatalogView::ArtistPage)
    }

    pub fn set_product_favorite(&self, owner: i64, product: i64, favorite: bool) -> Result<()> {
        let method = if favorite {
            "fave.addProduct"
        } else {
            "fave.removeProduct"
        };
        self.call::<Value>(
            method,
            &[("owner_id", owner.to_string()), ("id", product.to_string())],
        )?;
        Ok(())
    }

    /// `audio.followArtist`, как VkService в C#: artist_id, ref блока и device_id.
    pub fn follow_artist(&self, artist_id: &str, reference: Option<&str>) -> Result<()> {
        self.artist_subscription("audio.followArtist", artist_id, reference)
    }

    /// `audio.unfollowArtist`.
    pub fn unfollow_artist(&self, artist_id: &str, reference: Option<&str>) -> Result<()> {
        self.artist_subscription("audio.unfollowArtist", artist_id, reference)
    }

    pub fn set_curator_following(&self, curator_id: String, following: bool) -> Result<()> {
        let method = if following {
            "audio.followCurator"
        } else {
            "audio.unfollowCurator"
        };
        let mut params = vec![("curator_id", curator_id)];
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        self.call::<Value>(method, &params)?;
        Ok(())
    }

    fn artist_subscription(
        &self,
        method: &str,
        artist_id: &str,
        reference: Option<&str>,
    ) -> Result<()> {
        let mut params = vec![("artist_id", artist_id.to_owned())];
        if let Some(reference) = reference.filter(|id| !id.is_empty()) {
            params.push(("ref", reference.to_owned()));
        }
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        self.call::<Value>(method, &params)?;
        Ok(())
    }

    pub fn home_catalog(&self) -> Result<CatalogPage> {
        self.open_audio_catalog(None)
    }

    pub fn linked_catalog(&self, url: &str) -> Result<CatalogPage> {
        self.open_audio_catalog(Some(url))
    }

    fn open_audio_catalog(&self, url: Option<&str>) -> Result<CatalogPage> {
        let mut reply = self.catalog_call(
            "catalog.getAudio",
            url.into_iter().map(|url| ("url", url.to_owned())).collect(),
        )?;
        let home = reply
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.sections.as_ref())
            .and_then(|sections| {
                sections.iter().find(|section| {
                    section
                        .title
                        .as_deref()
                        .is_some_and(|title| title.trim().to_lowercase() == "главная")
                })
            })
            .map(|section| section.id.clone());
        if let Some(section) = home
            .filter(|_| url.is_none())
            .or_else(|| reply.default_section())
        {
            return self.catalog_section(&section, None, CatalogView::Home);
        }
        Ok(reply.into_page(CatalogView::Home, None))
    }

    pub fn named_catalog_section(&self, id: &str) -> Result<CatalogPage> {
        self.catalog_section(id, None, CatalogView::Home)
    }

    pub fn mix_settings(&self) -> Result<MixSettings> {
        #[derive(Deserialize)]
        struct Response {
            settings: MixSettings,
        }
        let mut params = vec![("mix_id", "common".into())];
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        Ok(self
            .call::<Response>("audio.getStreamMixSettings", &params)?
            .settings)
    }

    pub fn stream_mix(
        &self,
        own_music: bool,
        append: bool,
        options: &MixOptions,
    ) -> Result<Vec<Track>> {
        let mut params = vec![
            (
                "mix_id",
                if own_music { "my_music" } else { "common" }.into(),
            ),
            ("append", if append { "1" } else { "0" }.into()),
            ("count", "50".into()),
        ];
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        if !options.is_empty() {
            params.push(("options", serde_json::to_string(options)?));
        }
        self.call("audio.getStreamMixAudios", &params)
    }

    pub fn catalog_more(&self, cursor: &CatalogCursor, view: CatalogView) -> Result<CatalogPage> {
        self.catalog_section(&cursor.section, Some(&cursor.start), view)
    }

    fn catalog_section(
        &self,
        section: &str,
        cursor: Option<&str>,
        view: CatalogView,
    ) -> Result<CatalogPage> {
        let mut params = vec![
            ("section_id", section.to_owned()),
            ("need_blocks", "1".into()),
        ];
        if let Some(cursor) = cursor {
            params.push(("start_from", cursor.to_owned()));
        }
        Ok(self
            .catalog_call("catalog.getSection", params)?
            .into_page(view, Some(section)))
    }

    pub fn profile(&self) -> Result<Profile> {
        self.call::<Vec<Profile>>("users.get", &[])?
            .into_iter()
            .next()
            .context("VK не вернул профиль")
    }

    pub fn library(&self, owner_id: i64, offset: usize) -> Result<Page<Track>> {
        self.call(
            "audio.get",
            &[
                ("owner_id", owner_id.to_string()),
                ("count", "100".into()),
                ("offset", offset.to_string()),
            ],
        )
    }

    pub fn search(&self, query: &str, offset: usize) -> Result<Page<Track>> {
        self.call(
            "audio.search",
            &[
                ("q", query.into()),
                ("count", "50".into()),
                ("offset", offset.to_string()),
            ],
        )
    }

    pub fn playlists(&self, owner: i64, offset: usize, albums: bool) -> Result<PlaylistPage> {
        self.filtered_playlists(owner, offset, |item| item.owned_by(owner) != albums)
    }

    pub fn editable_playlists(&self, owner: i64, offset: usize) -> Result<PlaylistPage> {
        self.filtered_playlists(owner, offset, |item| item.editable_by(owner))
    }

    fn filtered_playlists(
        &self,
        owner: i64,
        mut offset: usize,
        include: impl Fn(&Playlist) -> bool,
    ) -> Result<PlaylistPage> {
        let mut rows = Vec::new();
        for _ in 0..5 {
            let page = self.call::<Page<Playlist>>(
                "audio.getPlaylists",
                &[
                    ("owner_id", owner.to_string()),
                    ("count", "50".into()),
                    ("offset", offset.to_string()),
                ],
            )?;
            let size = page.items.len();
            offset += size;
            rows.extend(page.items.into_iter().filter(&include));
            let more = size > 0 && (offset as u64) < page.count;
            if !rows.is_empty() || !more {
                return Ok(PlaylistPage {
                    rows,
                    next_offset: offset,
                    more,
                });
            }
        }
        Ok(PlaylistPage {
            rows,
            next_offset: offset,
            more: true,
        })
    }

    pub fn playlist(&self, playlist: &Playlist, offset: usize) -> Result<Page<Track>> {
        let (id, owner, key) = if let Some(original) = &playlist.original {
            (original.id, original.owner_id, original.access_key.as_str())
        } else {
            (playlist.id, playlist.owner_id, playlist.access_key.as_str())
        };
        if offset == 0 {
            if let Ok(page) = self.playlist_first_page(owner, id, key, 100) {
                return Ok(page);
            }
        }
        self.playlist_page(owner, id, key, offset)
    }

    fn playlist_page(&self, owner: i64, id: i64, key: &str, offset: usize) -> Result<Page<Track>> {
        self.call(
            "audio.get",
            &[
                ("owner_id", owner.to_string()),
                ("playlist_id", id.to_string()),
                ("access_key", key.into()),
                ("count", "100".into()),
                ("offset", offset.to_string()),
            ],
        )
    }

    pub fn recommendations(&self, owner: i64, offset: usize) -> Result<Page<Track>> {
        if offset == 0 {
            self.playlist_first_page(owner, -21, "", 100)
        } else {
            self.playlist_page(owner, -21, "", offset)
        }
    }

    pub fn similar_tracks(&self, track: &Track, offset: usize) -> Result<Page<Track>> {
        self.call(
            "audio.getRecommendations",
            &[
                ("target_audio", track.full_id()),
                ("offset", offset.to_string()),
                ("count", "250".into()),
                ("shuffle", "0".into()),
            ],
        )
    }

    pub fn playlist_recommendations(&self, track: &Track) -> Result<Vec<Track>> {
        #[derive(Deserialize)]
        struct Recommendations {
            #[serde(default, deserialize_with = "null_default")]
            items: Vec<Track>,
            #[serde(default, deserialize_with = "null_default")]
            audios: Vec<Track>,
        }

        let mut params = vec![("target_audio", track.full_id()), ("count", "100".into())];
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        let reply: Recommendations = self.call("audio.getRecommendations", &params)?;
        Ok(if reply.items.is_empty() {
            reply.audios
        } else {
            reply.items
        })
    }

    pub fn broadcast_track(&self, track: &Track) -> Result<()> {
        let _: Vec<i64> = self.call("audio.setBroadcast", &[("audio", track.full_id())])?;
        Ok(())
    }

    fn playlist_first_page(
        &self,
        owner: i64,
        id: i64,
        key: &str,
        size: usize,
    ) -> Result<Page<Track>> {
        #[derive(Deserialize)]
        struct PlaylistHeader {
            count: u64,
        }
        #[derive(Deserialize)]
        struct PlaylistFirstPage {
            audios: Vec<Track>,
            playlist: Option<PlaylistHeader>,
        }
        let result = self.call::<PlaylistFirstPage>(
            "execute.getPlaylist",
            &[
                ("owner_id", owner.to_string()),
                ("id", id.to_string()),
                ("access_key", key.into()),
                ("need_playlist", "1".into()),
                ("audio_count", size.to_string()),
                ("audio_offset", "0".into()),
                ("func_v", "10".into()),
                ("count", "10".into()),
                ("need_owner", "1".into()),
                ("lang", "ru".into()),
            ],
        )?;
        let count = result
            .playlist
            .map_or(result.audios.len() as u64, |playlist| playlist.count);
        Ok(Page {
            count,
            items: result.audios,
        })
    }

    pub fn friends(&self, offset: usize) -> Result<Page<Profile>> {
        self.call(
            "friends.get",
            &[
                ("count", "25".into()),
                ("offset", offset.to_string()),
                ("order", "name".into()),
                ("fields", "can_see_audio".into()),
            ],
        )
    }

    pub fn conversations(&self, offset: usize) -> Result<Page<Conversation>> {
        self.call::<ConversationsReply>(
            "messages.getConversations",
            &[
                ("offset", offset.to_string()),
                ("count", "50".into()),
                ("extended", "1".into()),
            ],
        )
        .map(ConversationsReply::into_page)
    }

    pub fn audio_attachments(&self, peer: i64, cursor: Option<&str>) -> Result<AudioAttachments> {
        #[derive(Deserialize)]
        struct ResultPage {
            items: Vec<MessageItem>,
            next_from: Option<String>,
        }
        #[derive(Deserialize)]
        struct MessageItem {
            attachment: MessageAttachment,
        }
        #[derive(Deserialize)]
        struct MessageAttachment {
            audio: Option<Track>,
        }
        let mut params = vec![
            ("peer_id", peer.to_string()),
            ("media_type", "audio".into()),
            ("count", "50".into()),
        ];
        if let Some(cursor) = cursor {
            params.push(("start_from", cursor.to_owned()));
        }
        let page: ResultPage = self.call("messages.getHistoryAttachments", &params)?;
        Ok(AudioAttachments {
            tracks: page
                .items
                .into_iter()
                .filter_map(|item| item.attachment.audio)
                .collect(),
            next: page
                .next_from
                .filter(|value| !value.is_empty() && Some(value.as_str()) != cursor),
        })
    }

    pub fn save_playlist(
        &self,
        owner: i64,
        playlist: Option<i64>,
        draft: PlaylistDraft,
        audio_ids: &[String],
    ) -> Result<Option<Playlist>> {
        let form = draft.form(owner, playlist, audio_ids);
        if playlist.is_some() {
            self.confirm("audio.editPlaylist", &form)?;
            Ok(None)
        } else {
            self.call("audio.createPlaylist", &form).map(Some)
        }
    }

    pub fn delete_playlist(&self, owner: i64, id: i64) -> Result<()> {
        self.confirm(
            "audio.deletePlaylist",
            &[
                ("owner_id", owner.to_string()),
                ("playlist_id", id.to_string()),
            ],
        )
    }

    pub fn add_to_playlist(&self, playlist: &Playlist, audio_ids: &[String]) -> Result<usize> {
        #[derive(Deserialize)]
        struct AddedAudio {
            #[serde(default, deserialize_with = "null_default")]
            audio_id: i64,
        }
        let added: Vec<AddedAudio> = self.call(
            "audio.addToPlaylist",
            &[
                ("owner_id", playlist.owner_id.to_string()),
                ("playlist_id", playlist.id.to_string()),
                ("audio_ids", audio_ids.join(",")),
            ],
        )?;
        let confirmed = added.iter().filter(|audio| audio.audio_id > 0).count();
        anyhow::ensure!(
            confirmed > 0 && confirmed <= audio_ids.len(),
            "VK не подтвердил добавление трека в плейлист"
        );
        Ok(confirmed)
    }

    pub fn remove_from_playlist(&self, playlist: &Playlist, track: &Track) -> Result<()> {
        self.confirm(
            "audio.removeFromPlaylist",
            &[
                ("owner_id", track.owner_id.to_string()),
                ("playlist_id", playlist.id.to_string()),
                ("audio_ids", track.full_id()),
            ],
        )
    }

    pub fn add_track(&self, track: &Track) -> Result<i64> {
        let mut params = vec![
            ("audio_id", track.id.to_string()),
            ("owner_id", track.owner_id.to_string()),
        ];
        if !track.access_key.is_empty() {
            params.push(("access_key", track.access_key.clone()));
        }
        let id: i64 = self.call("audio.add", &params)?;
        anyhow::ensure!(id > 0, "VK не вернул ID добавленного трека");
        Ok(id)
    }

    pub fn delete_track(&self, track: &Track) -> Result<()> {
        self.delete_library_track(track.owner_id, track.id)
    }

    pub fn delete_library_track(&self, owner: i64, id: i64) -> Result<()> {
        self.confirm(
            "audio.delete",
            &[
                ("audio_id", id.to_string()),
                ("owner_id", owner.to_string()),
            ],
        )
    }

    pub fn restore_library_track(&self, owner: i64, id: i64) -> Result<()> {
        let track: Value = self.call(
            "audio.restore",
            &[
                ("audio_id", id.to_string()),
                ("owner_id", owner.to_string()),
            ],
        )?;
        anyhow::ensure!(
            track.get("id").and_then(Value::as_i64) == Some(id),
            "VK не подтвердил восстановление трека"
        );
        Ok(())
    }

    fn confirm(&self, method: &str, params: &[(&str, String)]) -> Result<()> {
        let response = self.call::<Value>(method, params)?;
        match response {
            Value::Bool(true) => Ok(()),
            Value::Number(number) if number.as_i64() == Some(1) => Ok(()),
            _ => bail!("VK не подтвердил операцию"),
        }
    }

    pub fn set_dislike(&self, track: &Track, disliked: bool) -> Result<()> {
        self.confirm(
            if disliked {
                "audio.addDislike"
            } else {
                "audio.removeDislike"
            },
            &[("audio_ids", track.full_id())],
        )
    }

    pub fn audio_url(&self, track: &Track) -> Result<reqwest::Url> {
        let unavailable = |reason| UnavailableAudio {
            key: (track.owner_id, track.id),
            reason,
        };
        let url = if track.url.is_empty() {
            self.call::<Vec<Track>>(
                "audio.getById",
                &[("audios", format!("{}_{}", track.owner_id, track.id))],
            )?
            .into_iter()
            .next()
            .map(|audio| audio.url)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| unavailable("VK не вернул ссылку на трек"))?
        } else {
            track.url.clone()
        };
        let url =
            reqwest::Url::parse(&url).map_err(|_| unavailable("Некорректная ссылка на трек"))?;
        if url.scheme() != "https" {
            return Err(unavailable("VK вернул ссылку без HTTPS").into());
        }
        Ok(url)
    }

    pub fn lyrics(&self, track: &Track, source: i32) -> Result<Lyrics> {
        let mut lyrics = match source {
            1 => self.vk_lyrics(track)?,
            2 => self.genius_lyrics(track)?,
            3 => self.lrc_lyrics(track)?,
            _ => {
                // «Авто» выбирает источник с лучшей синхронизацией, а не
                // первый ответивший: у VK текст может быть без таймингов,
                // когда у LRCLib есть построчная синхронизация.
                let mut best = self
                    .vk_lyrics(track)
                    .ok()
                    .filter(|result| !result.text.is_empty());
                if sync_rank(best.as_ref()) < 2 {
                    if let Ok(candidate) = self.lrc_lyrics(track) {
                        if !candidate.text.is_empty()
                            && sync_rank(Some(&candidate)) > sync_rank(best.as_ref())
                        {
                            best = Some(candidate);
                        }
                    }
                }
                if best.is_none() {
                    if let Ok(candidate) = self.genius_lyrics(track) {
                        if !candidate.text.is_empty() {
                            best = Some(candidate);
                        }
                    }
                }
                best.unwrap_or_default()
            }
        };
        lyrics.fill_line_ends(track.duration);
        Ok(lyrics)
    }

    fn vk_lyrics(&self, track: &Track) -> Result<Lyrics> {
        let mut params = vec![("audio_id", track.full_id())];
        if let Some(device) = &self.catalog_device {
            params.push(("device_id", device.clone()));
        }
        let result = self
            .call::<Value>("audio.getLyrics", &params)
            .or_else(|error| match track.lyrics_id.filter(|&id| id > 0) {
                Some(id) => self.call("audio.getLyrics", &[("lyrics_id", id.to_string())]),
                None => Err(error),
            })?;
        Ok(Lyrics::parse(result))
    }

    fn lrc_lyrics(&self, track: &Track) -> Result<Lyrics> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Entry {
            track_name: String,
            artist_name: String,
            duration: Option<f64>,
            synced_lyrics: Option<String>,
            plain_lyrics: Option<String>,
        }
        let artist = track
            .artists()
            .next()
            .map_or(track.artist.as_str(), |(artist, _)| artist.name.as_str());
        let entries: Vec<Entry> = self
            .client
            .get("https://lrclib.net/api/search")
            .query(&[
                ("track_name", track.title.as_str()),
                ("artist_name", artist),
            ])
            .send()?
            .error_for_status()?
            .json()?;
        let Some(entry) = entries
            .into_iter()
            .filter(|entry| {
                same_label(&entry.track_name, &track.title)
                    && same_label(&entry.artist_name, artist)
            })
            .min_by_key(|entry| {
                entry.duration.map_or(u64::MAX, |duration| {
                    ((duration - f64::from(track.duration)).abs() * 1000.0) as u64
                })
            })
        else {
            return Ok(Lyrics::default());
        };
        if let Some(synced) = &entry.synced_lyrics {
            let lyrics = Lyrics::from_lrc(synced);
            if !lyrics.text.is_empty() {
                return Ok(lyrics);
            }
        }
        Ok(Lyrics::plain(
            entry.plain_lyrics.as_deref().unwrap_or(""),
            "LRCLib",
        ))
    }

    fn genius_lyrics(&self, track: &Track) -> Result<Lyrics> {
        let artist = track
            .artists()
            .next()
            .map_or(track.artist.as_str(), |(artist, _)| artist.name.as_str());
        let request = |path: &str| {
            self.client
                .get(format!("https://api.genius.com/{path}"))
                .header("X-Genius-Android-Version", "4.2.1")
                .header(
                    "User-Agent",
                    "Genius/4.2.1 (Android; Android 14; Pixel 7 Pro)",
                )
        };
        let search: Value = request("search")
            .query(&[("q", format!("{} {artist}", track.title))])
            .send()?
            .error_for_status()?
            .json()?;
        let id = search
            .pointer("/response/hits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|hit| hit.get("result"))
            .find(|hit| {
                hit.get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|title| same_label(title, &track.title))
                    && hit
                        .pointer("/primary_artist/name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| same_label(name, artist))
            })
            .and_then(|hit| hit.get("id"))
            .and_then(Value::as_i64);
        let Some(id) = id else {
            return Ok(Lyrics::default());
        };
        let song: Value = request(&format!("songs/{id}"))
            .query(&[("text_format", "plain")])
            .send()?
            .error_for_status()?
            .json()?;
        Ok(Lyrics::plain(
            song.pointer("/response/song/lyrics/plain")
                .and_then(Value::as_str)
                .unwrap_or(""),
            "Genius",
        ))
    }

    pub fn cover(&self, url: &str, edge: u32) -> Result<Cover> {
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let url = reqwest::Url::parse(url)?;
        anyhow::ensure!(url.scheme() == "https", "небезопасная ссылка обложки");
        let response = self.client.get(url).send()?.error_for_status()?;
        let mut bytes = Vec::new();
        response.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "слишком большая обложка");
        let mut decoder = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(2048);
        limits.max_image_height = Some(2048);
        limits.max_alloc = Some(16 * 1024 * 1024);
        decoder.limits(limits);
        let image = decoder.decode()?.thumbnail(edge, edge).into_rgb8();
        let (width, height) = image.dimensions();
        Ok(Cover {
            width,
            height,
            rgb: image.into_raw(),
        })
    }

    fn call<T: DeserializeOwned>(&self, method: &str, params: &[(&str, String)]) -> Result<T> {
        let mut token = self.token();
        let mut can_refresh = true;
        loop {
            match self.call_once(method, params, &token)? {
                Reply::Success { response } => return Ok(response),
                Reply::Error { error } => {
                    // C# продлевает токен на кодах 5, 1117 и 1114 и повторяет запрос один раз.
                    if can_refresh && matches!(error.error_code, 5 | 1117 | 1114) {
                        can_refresh = false;
                        if let Some(renewed) = self.refresh_token(&token) {
                            token = renewed;
                            continue;
                        }
                    }
                    return Err(error.into());
                }
            }
        }
    }

    fn call_once<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &[(&str, String)],
        token: &str,
    ) -> Result<Reply<T>> {
        let mut form: Vec<(&str, &str)> = params
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        form.extend([("access_token", token), ("v", API_VERSION)]);
        self.client
            .post(format!("{API}/{method}"))
            .form(&form)
            .send()
            .and_then(Response::error_for_status)
            .context("Ошибка соединения с VK")?
            .json::<Reply<T>>()
            .context("Не удалось прочитать ответ VK")
    }

    /// Продлевает токен через `web_token`, как `WebSessionTokenRefreshHandler`.
    fn refresh_token(&self, rejected: &str) -> Option<String> {
        self.refresh_with(
            rejected,
            |snapshot, user| web::refresh(&self.client, snapshot, Some(user)),
            |token| match self
                .call_once::<Vec<Profile>>("users.get", &[], token)
                .ok()?
            {
                Reply::Success { response } => response.first().map(|profile| profile.id),
                Reply::Error { .. } => None,
            },
        )
    }

    fn refresh_with(
        &self,
        rejected: &str,
        renew: impl FnOnce(&str, i64) -> Result<web::Refreshed>,
        identify: impl FnOnce(&str) -> Option<i64>,
    ) -> Option<String> {
        let _guard = self.refresh.lock().ok()?;
        let current = self.token();
        if current != rejected {
            // Другой запрос уже обновил токен — повторяем с ним.
            return Some(current);
        }
        let snapshot = self.web_session.lock().ok()?.clone()?;
        let user = (*self.user_id.lock().ok()?)?;
        let refreshed = renew(&snapshot, user).ok()?;
        if identify(&refreshed.token) != Some(user) {
            return None;
        }
        let enabled = self.persist_session.lock().ok()?;
        *self.token.lock().ok()? = refreshed.token.clone();
        *self.web_session.lock().ok()? = Some(refreshed.snapshot);
        if *enabled {
            let _ = self.write_session(None);
        }
        Some(refreshed.token)
    }
}

fn same_label(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

fn vk_flag<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(value == Value::Bool(true) || value.as_i64() == Some(1))
}

fn null_default<'de, T: Deserialize<'de> + Default, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::{
        artist_search_key, artists_from_search_tracks, home_destination, pause_hint, sync_rank,
        CatalogReply, CatalogView, HomeDestination, HomeShelfKind, Lyrics, Playlist, TimedLine,
        Track,
    };
    use serde_json::json;

    #[test]
    fn unusable_cached_streams_are_reported_as_track_specific_failures() {
        let vk = super::Vk::new("fixture".into()).unwrap();
        let mut track = Track {
            owner_id: 7,
            id: 2,
            url: "http://example.invalid/audio.mp3".into(),
            ..Track::default()
        };
        let failure = vk.audio_url(&track).unwrap_err();
        assert_eq!(
            failure
                .downcast_ref::<super::UnavailableAudio>()
                .unwrap()
                .key,
            (7, 2)
        );
        track.url = "https://example.invalid/audio.mp3".into();
        assert!(vk.audio_url(&track).is_ok());
    }
    #[test]
    fn playlist_creation_sends_selected_tracks_with_the_draft() {
        let draft = || super::PlaylistDraft {
            title: "Новый плейлист".into(),
            description: "Из выделения".into(),
            hidden: true,
        };
        let ids = ["5_4".into(), "-3_9".into()];
        let creation = draft().form(12, None, &ids);
        assert!(creation.contains(&("audio_ids", "5_4,-3_9".into())));
        assert!(creation.contains(&("no_discover", "1".into())));
        assert!(!draft()
            .form(12, None, &[])
            .iter()
            .any(|(key, _)| *key == "audio_ids"));
        let edit = draft().form(12, Some(17), &ids);
        assert!(edit.contains(&("playlist_id", "17".into())));
        assert!(!edit.iter().any(|(key, _)| *key == "audio_ids"));
    }

    #[test]
    fn reads_dislikes_as_boolean_or_numeric_track_flags() {
        for (flag, expected) in [
            (json!(true), true),
            (json!(1), true),
            (json!(0), false),
            (json!(null), false),
        ] {
            let track: Track = serde_json::from_value(json!({
                "id": 2, "owner_id": 1, "title": "Трек", "artist": "Артист",
                "duration": 90, "dislike": flag
            }))
            .unwrap();
            assert_eq!(track.dislike, expected);
        }
    }

    #[test]
    fn auto_source_ranks_the_best_synchronization() {
        let plain = Lyrics::plain("Первая строка\nВторая строка", "VK");
        assert_eq!(sync_rank(Some(&plain)), 1);
        let mut timed = Lyrics::plain("", "LRCLib");
        timed.text = vec!["Первая строка".into()];
        timed.timed = vec![TimedLine::new(1000, 2000, "Первая строка")];
        assert_eq!(sync_rank(Some(&timed)), 2);
        timed.timed[0].exact_words = true;
        assert_eq!(sync_rank(Some(&timed)), 3);
        assert_eq!(sync_rank(None), 0);
        assert_eq!(sync_rank(Some(&Lyrics::default())), 0);
    }

    #[test]
    fn refresh_reuses_current_token_when_another_job_already_replaced_it() {
        let mut vk = super::Vk::new("fresh".into()).unwrap();
        vk.set_web_session(Some("[]".into()));
        assert_eq!(vk.refresh_token("stale").as_deref(), Some("fresh"));
        assert_eq!(vk.token(), "fresh");
    }

    #[test]
    fn refresh_requires_a_bound_account_and_checks_the_new_token() {
        let mut vk = super::Vk::new("expired".into()).unwrap();
        vk.set_web_session(Some("saved-cookies".into()));
        let renew = |snapshot: &str, account| {
            assert_eq!(snapshot, "saved-cookies");
            assert_eq!(account, 42);
            Ok(crate::web::Refreshed {
                token: "fresh".into(),
                snapshot: "fresh-cookies".into(),
            })
        };
        assert!(vk
            .refresh_with("expired", |_, _| panic!("unbound cookies"), |_| None)
            .is_none());
        vk.set_user_id(42);
        assert!(vk.refresh_with("expired", renew, |_| Some(43)).is_none());
        assert_eq!(vk.token(), "expired");
        let refreshed = vk.refresh_with("expired", renew, |token| {
            assert_eq!(token, "fresh");
            Some(42)
        });
        assert_eq!(refreshed.as_deref(), Some("fresh"));
        assert_eq!(
            vk.web_session.lock().unwrap().as_deref(),
            Some("fresh-cookies")
        );
    }

    #[test]
    fn home_catalog_resolves_banner_and_link_blocks_in_order() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section": {"id":"home","blocks":[
                {"catalog_banner_ids":[12,7]},
                {"links_ids":["recent"],"next_from":"more","id":"links"}
            ]},
            "catalog_banners":[
                {"id":7,"title":"Album","click_action":{"action":{"url":"https://vk.ru/music/album/-2_9_key"}}},
                {"id":12,"title":"Collection","buttons":[{"action":{"type":"open_section","target":"discover"}}]}
            ],
            "links":[{"id":"recent","title":"Recent","url":"https://vk.ru/audio?section=recent"}]
        })).unwrap();
        let catalog = reply.into_page(CatalogView::Home, None);
        assert!(catalog.shelves[0].kind == HomeShelfKind::Banners);
        assert_eq!(catalog.shelves[0].ids, ["12", "7"]);
        assert!(catalog.shelves[1].kind == HomeShelfKind::Links);
        assert_eq!(catalog.next[0].section, "links");
        assert!(
            matches!(catalog.home_entries[0].destination, Some(HomeDestination::Playlist { owner: -2, id: 9, ref access_key }) if access_key == "key")
        );
        assert!(
            matches!(catalog.home_entries[1].destination, Some(HomeDestination::Section(ref section)) if section == "discover")
        );
        assert!(matches!(
            catalog.home_entries[2].destination,
            Some(HomeDestination::CatalogUrl(_))
        ));
        assert!(home_destination("file:///C:/snailx.exe", None).is_none());
    }

    #[test]
    fn catalog_collections_follow_block_order_and_keep_page_cursors() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section": {"id":"results", "next_from":"next-section", "blocks":[
                {"id":"shelf", "playlists_ids":["-7_20","3_4","-7_20","8_9"], "next_from":"next-shelf"}
            ]},
            "playlists":[
                {"id":4, "owner_id":3, "title":"Playlist"},
                {"id":20, "owner_id":-7, "title":"Album", "description": null, "access_key": null, "thumbs": null},
                {"id":5, "owner_id":3, "title":"Unrelated"},
                {"owner_id":8, "title":"Invalid"}
            ]
        })).unwrap();
        let page = reply.into_page(CatalogView::Collections, Some("requested"));
        assert_eq!(
            page.rows
                .iter()
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>(),
            ["Album", "Playlist"]
        );
        assert_eq!(
            page.next
                .iter()
                .map(|cursor| (cursor.section.as_str(), cursor.start.as_str()))
                .collect::<Vec<_>>(),
            [("shelf", "next-shelf"), ("requested", "next-section")]
        );
    }

    #[test]
    fn artist_search_and_detail_resolve_their_own_catalog_blocks() {
        let payload = json!({
            "section": {"id":"results", "blocks":[
                {"id":"artists", "artists_ids":["second", "first"], "next_from":"next-artists"},
                {"id":"music", "audios_ids":["-8_3"], "playlists_ids":["-8_4"], "next_from":"next-music"}
            ]},
            "artists":[
                {"id":"first", "name":"First"},
                {"id":"second", "name":"Second", "photo":[{"url":"small","width":68},{"url":"large","width":300}]}
            ],
            "audios":[{"id":3,"owner_id":-8,"title":"Track","artist":"Second","duration":100}],
            "playlists":[{"id":4,"owner_id":-8,"title":"Album"}]
        });
        let search: CatalogReply = serde_json::from_value(payload.clone()).unwrap();
        let search = search.into_page(CatalogView::Artists, None);
        assert_eq!(search.artists[0].id, "second");
        assert_eq!(search.artists[0].cover_url(220), Some("large"));
        assert_eq!(search.next[0].section, "artists");
        assert!(search.rows.is_empty());
        let detail: CatalogReply = serde_json::from_value(payload).unwrap();
        let detail = detail.into_page(CatalogView::ArtistPage, None);
        assert_eq!(detail.tracks[0].full_id(), "-8_3");
        assert_eq!(detail.rows[0].title, "Album");
        // Страница исполнителя теперь читает и блок artist/artists, и блок треков.
        assert_eq!(
            detail
                .next
                .iter()
                .map(|cursor| (cursor.section.as_str(), cursor.start.as_str()))
                .collect::<Vec<_>>(),
            [("artists", "next-artists"), ("music", "next-music")]
        );
    }

    #[test]
    fn search_uses_the_matching_section_and_excludes_recommendations() {
        let payload = json!({
            "catalog":{"default_section":"mixed","sections":[
                {"id":"mixed","blocks":[
                    {"id":"recs","data_type":"music_playlists","layout":{"name":"recomms_slider"},
                     "playlists_ids":["1_1"],"next_from":"recommendations"},
                    {"id":"artists","data_type":"artists","artists_ids":["artist"]}
                ]},
                {"id":"collections","blocks":[
                    {"id":"results","data_type":"music_playlists","playlists_ids":["1_2"],
                     "next_from":"matches"}
                ]}
            ]},
            "artists":[{"id":"artist","name":"Artist"}],
            "playlists":[{"id":1,"owner_id":1,"title":"Suggested"},
                         {"id":2,"owner_id":1,"title":"Match"}]
        });
        let mut collections: CatalogReply = serde_json::from_value(payload.clone()).unwrap();
        let id = collections.select_search_section(CatalogView::Collections);
        assert_eq!(id.as_deref(), Some("collections"));
        let results = collections.into_page(CatalogView::Collections, id.as_deref());
        assert_eq!(results.rows[0].title, "Match");
        assert_eq!(results.next[0].start, "matches");

        let mut artists: CatalogReply = serde_json::from_value(payload).unwrap();
        let id = artists.select_search_section(CatalogView::Artists);
        assert_eq!(id.as_deref(), Some("mixed"));
        assert_eq!(
            artists
                .into_page(CatalogView::Artists, id.as_deref())
                .artists[0]
                .id,
            "artist"
        );

        let irrelevant: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"mixed","next_from":"generic","blocks":[
                {"id":"unrelated","data_type":"music_recommended_playlists",
                 "playlists_ids":["1_1"],"next_from":"recommendations"}
            ]},
            "playlists":[{"id":1,"owner_id":1,"title":"Suggested"}]
        }))
        .unwrap();
        let empty = irrelevant.into_page(CatalogView::Collections, None);
        assert!(empty.rows.is_empty() && empty.next.is_empty());
    }

    #[test]
    fn artist_lookup_uses_real_artist_ids_from_matching_track_credits() {
        let item: Track = serde_json::from_value(json!({
            "id": 1, "owner_id": 1, "title": "Сингл", "artist": "Дуэт", "duration": 100,
            "main_artists": [{"id":"artist_1","name":"Алёна  Петрова"}],
            "featured_artists": [{"id":"artist_2","name":"Другой артист"},{"name":"Алёна Петрова"}]
        }))
        .unwrap();
        let query = artist_search_key("АЛЕНА ПЕТРОВА");
        let tracks = [item];
        let matches: Vec<_> = artists_from_search_tracks(&tracks, &query)
            .map(|artist| artist.id.as_str())
            .collect();
        assert_eq!(matches, ["artist_1"]);
    }

    #[test]
    fn merch_catalog_uses_server_order_and_keeps_product_availability() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"artist","blocks":[
                {"id":"merch","data_type":"market_items","layout":{"name":"double_stacked_list"},
                 "market_item_ids":["-3_2","-3_1"],"next_from":"more",
                 "market_items":[{"owner_id":-3,"id":1,"title":"Винил"}]}
            ]},
            "market_items":[{
                "owner_id":-3,"id":2,"title":"Футболка","availability":1,
                "is_favorite":true,"price":{"amount":"149990","currency":{"title":"₽"}},
                "thumb_photo":"https://example.com/product.jpg",
                "market_url":"https://vk.com/market/product","url":"https://example.com/product"
            }]
        }))
        .unwrap();
        let page = reply.into_page(CatalogView::ArtistPage, None);
        assert_eq!(page.shelves[0].kind, HomeShelfKind::MerchDouble);
        assert_eq!(page.shelves[0].ids, ["-3_2", "-3_1"]);
        assert_eq!(page.next[0].start, "more");
        let product = &page.home_entries[0];
        assert_eq!(product.subtitle, "1499.90 ₽");
        let detail = product.merch.as_ref().unwrap();
        assert!(!detail.available && detail.favorite);
        assert!(
            matches!(&product.destination, Some(HomeDestination::Browser(url)) if url.host_str() == Some("vk.com"))
        );
        assert_eq!(
            product.cover_url(192),
            Some("https://example.com/product.jpg")
        );
    }

    #[test]
    fn catalog_communities_and_owners_resolve_refs_and_open_safe_links() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"home","blocks":[
                {"id":"community","data_type":"groups","layout":{"name":"items"},
                 "group_ids":[999],"group_items":[{"id":11},{"id":12}]},
                {"data_type":"groups_items","group_ids":[12]},
                {"data_type":"music_owners","layout":{"name":"owner_cell"},
                 "music_owners_ids":["owner"]},
                {"data_type":"music_owners_owner_cell","music_owners":[
                    {"id":"inline","title":"Без ссылки","url":"file:///example"}
                 ]}
            ]},
            "groups":[
                {"id":12,"name":"Другая группа","screen_name":"//other.example/path"},
                {"id":11,"name":"Джаз","screen_name":"jazz.radio","members_count":42,
                 "photo_100":"https://example.com/small.jpg","photo_200":"https://example.com/large.jpg"}
            ],
            "music_owners":[
                {"id":"owner","title":"Студия","subtitle":"Музыка",
                 "image":[{"url":"https://example.com/studio.jpg","width":200}],
                 "url":"https://vk.ru/audio?catalog=studio"}
            ]
        })).unwrap();
        let page = reply.into_page(CatalogView::Home, None);
        assert_eq!(
            page.shelves
                .iter()
                .map(|shelf| shelf.kind)
                .collect::<Vec<_>>(),
            [
                HomeShelfKind::Community,
                HomeShelfKind::Community,
                HomeShelfKind::MusicOwner,
                HomeShelfKind::MusicOwner
            ]
        );
        assert_eq!(page.shelves[0].ids, ["11"]);
        let community = page
            .home_entries
            .iter()
            .find(|entry| entry.id == "11")
            .unwrap();
        assert_eq!(community.subtitle, "42 подписчиков");
        assert_eq!(
            community.cover_url(200),
            Some("https://example.com/large.jpg")
        );
        assert!(
            matches!(&community.destination, Some(HomeDestination::Browser(url))
            if url.as_str() == "https://vk.ru/jazz.radio")
        );
        assert!(
            matches!(&page.home_entries[0].destination, Some(HomeDestination::Browser(url))
            if url.as_str() == "https://vk.ru/club12")
        );
        let owner = page
            .home_entries
            .iter()
            .find(|entry| entry.id == "owner")
            .unwrap();
        assert_eq!(owner.cover_url(200), Some("https://example.com/studio.jpg"));
        assert!(
            matches!(&owner.destination, Some(HomeDestination::Browser(url))
            if url.as_str() == "https://vk.ru/audio?catalog=studio")
        );
        assert!(page
            .home_entries
            .iter()
            .find(|entry| entry.id == "inline")
            .unwrap()
            .destination
            .is_none());
    }

    #[test]
    fn search_landing_keeps_suggestion_order_and_context() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section": {"id":"search","blocks":[
                {"data_type":"placeholder","layout":{"name":"placeholder_big"},"placeholder_ids":["intro"]},
                {"id":"search-shelf","data_type":"search_suggestions","layout":{"name":"list"},
                 "suggestions_ids":["second","first"],"next_from":"later"}
            ]},
            "suggestions":[
                {"id":"first","title":"Запрос"},
                {"id":"second","title":"Джаз","subtitle":"Жанр","context":"vk:opaque"},
                {"id":"blank","title":" "}
            ],
            "placeholders":[{"id":"intro","text":"Найдите музыку"}]
        })).unwrap();
        let page = reply.into_page(CatalogView::SearchLanding, None);
        assert_eq!(page.shelves[0].kind, HomeShelfKind::Placeholder);
        assert_eq!(page.shelves[1].kind, HomeShelfKind::SuggestionList);
        assert_eq!(page.shelves[1].ids, ["second", "first"]);
        assert_eq!(page.next[0].section, "search-shelf");
        assert_eq!(page.next[0].start, "later");
        assert!(matches!(&page.home_entries[1].destination,
            Some(HomeDestination::SearchSuggestion { query, context })
            if query == "Джаз" && context.as_deref() == Some("vk:opaque")));
        assert_eq!(page.home_entries[2].title, "Найдите музыку");

        let bare: CatalogReply = serde_json::from_value(json!({
            "suggestions":[{"title":"Музыка"},{"title":"Музыка","context":"genre"}]
        }))
        .unwrap();
        let bare = bare.into_page(CatalogView::SearchLanding, None);
        assert_eq!(bare.shelves[0].kind, HomeShelfKind::Suggestions);
        assert_eq!(bare.shelves[0].ids.len(), 2);
        assert_ne!(bare.shelves[0].ids[0], bare.shelves[0].ids[1]);
    }

    #[test]
    fn video_catalog_preserves_ids_and_uses_the_supplied_browser_player() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"artist","blocks":[
                {"id":"clips","data_type":"artist_videos","layout":{"name":"list"},
                 "videos_ids":["-4_2"],"artist_videos_ids":["-4_1"],"next_from":"more"},
                {"data_type":"videos","videos":[
                    {"owner_id":-4,"id":3,"title":"Недоступное","player":"file:///video"}
                ]}
            ]},
            "videos":[{"owner_id":-4,"id":2,"title":"Клип",
                "main_artists":[{"name":"Первый"},{"name":""},{"name":"Второй"}],
                "genres":[{"name":"Рок"}],
                "first_frame":[{"url":"https://example.com/frame.jpg","width":320}],
                "player":"https://vk.com/video_ext.php?oid=-4&id=2"
            }],
            "artist_videos":[{"owner_id":-4,"id":1,"title":"Концерт",
                "image":[{"url":"https://example.com/cover.jpg","width":320}]}]
        }))
        .unwrap();
        let page = reply.into_page(CatalogView::ArtistPage, None);
        assert_eq!(page.shelves[0].kind, HomeShelfKind::VideoList);
        assert_eq!(page.shelves[0].ids, ["-4_2", "-4_1"]);
        assert_eq!(page.shelves[1].kind, HomeShelfKind::Videos);
        assert_eq!(page.shelves[1].ids, ["-4_3"]);
        assert_eq!(page.next[0].section, "clips");
        let clip = &page.home_entries[0];
        assert_eq!(clip.subtitle, "Первый, Второй");
        assert_eq!(clip.description, "Рок");
        assert_eq!(clip.cover_url(320), Some("https://example.com/frame.jpg"));
        assert!(
            matches!(&clip.destination, Some(HomeDestination::Browser(url))
            if url.as_str() == "https://vk.com/video_ext.php?oid=-4&id=2")
        );
        assert!(page.home_entries[2].destination.is_none());

        let continuation: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"clips","next_from":"further"},
            "videos":[{"owner_id":-4,"id":4}]
        }))
        .unwrap();
        let page = continuation.into_page(CatalogView::ArtistPage, Some("clips"));
        assert_eq!(page.shelves[0].ids, ["-4_4"]);
        assert_eq!(page.next[0].start, "further");
    }

    #[test]
    fn catalog_concerts_keep_order_and_purchase_links_separate() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"home","blocks":[
                {"id":"concert-slider","data_type":"concerts","layout":{"name":"slider"},
                 "concerts_ids":["second","first"],"next_from":"next-concerts"},
                {"id":"concert-list","data_type":"concerts","layout":{"name":"list"},
                 "concerts":[{"concert_data":{"id":"third"}}]}
            ]},
            "concerts":[
                {"concert_data":{"id":"first","page_url":"https://example.com/event"}},
                {"concert_data":{"id":"second","start_datetime":"2026-11-24T23:30:00-05:00",
                                 "city":{"title":"Москва"},"min_price":990,
                                 "page_url":"https://vk.com/audio?catalog=events"},
                 "purchase_action":{"title":"Билеты","action":{"url":"https://example.com/tickets"}}}
            ]
        })).unwrap();
        let result = reply.into_page(CatalogView::Home, None);
        assert_eq!(result.shelves[0].ids, ["second", "first"]);
        assert_eq!(result.shelves[1].kind, HomeShelfKind::ConcertList);
        assert_eq!(result.next[0].start, "next-concerts");
        let first = &result.home_entries[0];
        assert_eq!(
            first
                .concert
                .as_ref()
                .unwrap()
                .purchase_url
                .as_ref()
                .unwrap()
                .path(),
            "/event"
        );
        let second = &result.home_entries[1];
        assert_eq!(second.description, "Москва • 24 ноября 2026");
        assert!(matches!(
            second.destination,
            Some(HomeDestination::Browser(_))
        ));
        let details = second.concert.as_ref().unwrap();
        assert_eq!(details.date_badge, "24\nНОЯ");
        assert_eq!(details.price, "от 990 ₽");
        assert_eq!(details.purchase_url.as_ref().unwrap().path(), "/tickets");
        assert!(result.home_entries[2]
            .concert
            .as_ref()
            .unwrap()
            .purchase_url
            .is_none());
    }

    #[test]
    fn track_credit_order_distinguishes_main_and_featured_artists() {
        let track: Track = serde_json::from_value(json!({
            "id": 1, "owner_id": 2, "title": "Track", "artist": "Lead", "duration": 30,
            "main_artists": [{"id": "1", "name": "Lead"}, {"id": null, "name": "Incomplete"}],
            "featured_artists": [{"id": "2", "name": "Guest"}]
        }))
        .unwrap();
        assert_eq!(
            track
                .artists()
                .map(|(artist, featured)| (artist.name.as_str(), featured))
                .collect::<Vec<_>>(),
            [("Lead", false), ("Guest", true)]
        );
    }

    #[test]
    fn reads_legacy_and_timestamped_lyrics() {
        let plain = Lyrics::parse(json!({"text": "первая\nвторая"}));
        assert_eq!(plain.text, ["первая", "вторая"]);
        let timed = Lyrics::parse(json!({"lyrics":{"timestamps":[
            {"begin":2000,"line":"вторая"},
            {"begin":1000,"line":"первая"}
        ]}}));
        assert_eq!(timed.text, plain.text);
        assert_eq!(timed.timed[0].begin, 1000);
    }

    #[test]
    fn lrc_uses_next_line_and_track_end_for_highlighting() {
        let mut lyrics =
            Lyrics::from_lrc("[ar:Fixture]\n[00:05.15][00:09.0]Second\n[00:02.500]First");
        lyrics.fill_line_ends(12);
        assert_eq!(lyrics.source, "LRCLib");
        assert_eq!(lyrics.text, ["First", "Second", "Second"]);
        assert_eq!(
            lyrics
                .timed
                .iter()
                .map(|line| (line.begin, line.end))
                .collect::<Vec<_>>(),
            [(2500, 5150), (5150, 9000), (9000, 12000)]
        );
    }

    #[test]
    fn reads_enhanced_lrc_word_timings_and_keeps_them_exact() {
        let mut lyrics = Lyrics::from_lrc("[00:10.00]<00:10.00>hello <00:11.20>world");
        lyrics.fill_line_ends(20);
        let words = lyrics.timed[0]
            .syllables
            .iter()
            .map(|syllable| (syllable.text.clone(), syllable.begin, syllable.end))
            .collect::<Vec<_>>();
        assert!(lyrics.timed[0].exact_words);
        assert_eq!(lyrics.timed[0].begin, 10_000);
        assert_eq!(lyrics.timed[0].end, 20_000);
        assert_eq!(
            words,
            [
                ("hello ".into(), 10_000, 11_200),
                ("world".into(), 11_200, 20_000)
            ]
        );
        let analysis = crate::align::Analysis {
            silences: vec![(0, 15_000)],
            onsets: vec![10_500],
            dips: Vec::new(),
            short_gaps: Vec::new(),
        };
        crate::align::apply(&mut lyrics.timed, &analysis);
        assert_eq!(lyrics.timed[0].syllables[0].begin, 10_000);
        assert_eq!(lyrics.timed[0].syllables[1].begin, 11_200);
    }

    #[test]
    fn reads_lrc_syllables_without_inserting_spaces_or_losing_a_single_tag() {
        let mut lyrics = Lyrics::from_lrc(concat!(
            "[00:10.00]<00:10.00>Ка<00:10.30>тя <00:10.75>мил<00:11.10>тей<00:11.90>\n",
            "[00:15.00]<00:15.10>Строка\n",
        ));
        lyrics.fill_line_ends(20);
        assert_eq!(lyrics.text, ["Катя милтей", "Строка"]);
        let line = &lyrics.timed[0];
        assert!(line.exact_words);
        let values: Vec<_> = line
            .syllables
            .iter()
            .map(|part| (part.text.as_str(), part.begin, part.end))
            .collect();
        assert_eq!(
            values,
            [
                ("Ка", 10_000, 10_300),
                ("тя ", 10_300, 10_750),
                ("мил", 10_750, 11_100),
                ("тей", 11_100, 11_900),
            ]
        );
        let single = &lyrics.timed[1];
        assert!(single.exact_words);
        assert_eq!(single.syllables[0].begin, 15_100);
    }

    #[test]
    fn word_syllables_split_words_and_share_the_line_duration() {
        let mut lyrics = Lyrics::parse(json!({"lyrics":{"timestamps":[
            {"begin":1000,"end":3000,"line":"hello world"}
        ]}}));
        lyrics.fill_line_ends(0);
        let line = &lyrics.timed[0];
        assert_eq!(
            line.syllables
                .iter()
                .map(|syllable| syllable.text.as_str())
                .collect::<Vec<_>>(),
            ["hello ", "world"]
        );
        assert_eq!(
            line.syllables
                .iter()
                .map(|syllable| (syllable.begin, syllable.end))
                .collect::<Vec<_>>(),
            [(1000, 2091), (2091, 3000)]
        );
    }

    #[test]
    fn word_syllables_clamp_short_lines_and_keep_empty_text() {
        let mut lyrics = Lyrics::parse(json!({"lyrics":{"timestamps":[
            {"begin":1000,"end":1050,"line":"a b"},
            {"begin":5000,"end":5010,"line":""}
        ]}}));
        lyrics.fill_line_ends(0);
        assert_eq!(lyrics.timed[0].end, 1120);
        assert_eq!(
            lyrics.timed[0]
                .syllables
                .iter()
                .map(|syllable| (syllable.begin, syllable.end))
                .collect::<Vec<_>>(),
            [(1000, 1080), (1080, 1120)]
        );
        assert_eq!(lyrics.timed[1].end, 5120);
        assert_eq!(lyrics.timed[1].syllables.len(), 1);
        assert_eq!(lyrics.timed[1].syllables[0].text, " ");
        assert_eq!(lyrics.timed[1].syllables[0].begin, 5000);
        assert_eq!(lyrics.timed[1].syllables[0].end, 5120);
    }

    #[test]
    fn last_line_without_a_duration_lasts_five_seconds() {
        let mut lyrics =
            Lyrics::parse(json!({"lyrics":{"timestamps":[{"begin":1000,"line":"x"}]}}));
        lyrics.fill_line_ends(0);
        assert_eq!(lyrics.timed[0].end, 6000);
    }

    #[test]
    fn pause_hint_points_to_the_next_line_split_by_a_long_gap() {
        let lyrics = vec![
            TimedLine::new(0, 1000, "one"),
            TimedLine::new(3000, 4000, "two"),
        ];
        assert_eq!(pause_hint(&lyrics, 500), None);
        assert_eq!(pause_hint(&lyrics, 1000), Some((1, 0.0)));
        let (row, fill) = pause_hint(&lyrics, 1500).unwrap();
        assert_eq!(row, 1);
        assert!((fill - 0.25).abs() < 0.001);
        let (row, fill) = pause_hint(&lyrics, 2500).unwrap();
        assert_eq!(row, 1);
        assert!((fill - 0.75).abs() < 0.001);
        assert_eq!(pause_hint(&lyrics, 3500), None);
        assert_eq!(pause_hint(&lyrics, 4100), None);
    }

    #[test]
    fn home_catalog_keeps_server_shelf_titles_and_order() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"home","blocks":[
                {"layout":{"title":"Подборки недели"},"playlists_ids":["2_9"]},
                {"layout":{"title":"Новые треки"},"audios_ids":["2_8"]}
            ]},
            "playlists":[{"id":9,"owner_id":2,"title":"Playlist"}],
            "audios":[{"id":8,"owner_id":2,"title":"Track","artist":"Artist","duration":120}]
        }))
        .unwrap();
        let page = reply.into_page(CatalogView::Home, None);
        assert_eq!(
            page.shelves
                .iter()
                .map(|shelf| shelf.title.as_str())
                .collect::<Vec<_>>(),
            ["Подборки недели", "Новые треки"]
        );
        assert_eq!(page.shelves[0].ids, ["2_9"]);
        assert_eq!(page.tracks[0].id, 8);
    }

    #[test]
    fn home_dispatches_blocks_by_data_type_like_the_csharp_selector() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"home","blocks":[
                {"data_type":"none","layout":{"name":"separator"}},
                {"id":"hdr","data_type":"none","layout":{"title":"Заголовок","subtitle":"Подзаголовок"},
                 "actions":[{"section_id":"section_1"}]},
                {"data_type":"texts","text_ids":["t1"]},
                {"id":"act","data_type":"action","layout":{"name":"horizontal_buttons"},"actions":[
                    {"title":"Кнопка","section_id":"section_2"},
                    {"title":"Ссылка","action":{"type":"open_url","url":"https://vk.ru/audio?catalog=my_audios"}}
                ]},
                {"data_type":"music_audios","layout":{"name":"list","title":"Чарт"},"audios_ids":["2_8"]},
                {"data_type":"music_audios","layout":{"name":"triple_stacked_slider"},"audios_ids":["2_8"]},
                {"data_type":"audio_stream_mixes","audio_stream_mixes_ids":["common"]}
            ]},
            "texts":[{"id":"t1","text":"Текст объявления"}],
            "audios":[{"id":8,"owner_id":2,"title":"Track","artist":"Artist","duration":120}]
        }))
        .unwrap();
        let page = reply.into_page(CatalogView::Home, None);
        assert_eq!(
            page.shelves
                .iter()
                .map(|shelf| shelf.kind)
                .collect::<Vec<_>>(),
            [
                HomeShelfKind::Separator,
                HomeShelfKind::Title,
                HomeShelfKind::Texts,
                HomeShelfKind::Buttons,
                HomeShelfKind::TracksFull,
                HomeShelfKind::Tracks,
            ]
        );
        assert_eq!(page.shelves[4].title, "Чарт");
        let title = page
            .home_entries
            .iter()
            .find(|entry| entry.kind == HomeShelfKind::Title)
            .unwrap();
        assert_eq!(title.title, "Заголовок");
        assert_eq!(title.subtitle, "Подзаголовок");
        assert!(
            matches!(title.destination, Some(HomeDestination::Section(ref id)) if id == "section_1")
        );
        let text = page
            .home_entries
            .iter()
            .find(|entry| entry.kind == HomeShelfKind::Texts)
            .unwrap();
        assert_eq!(text.title, "Текст объявления");
        let buttons: Vec<_> = page
            .home_entries
            .iter()
            .filter(|entry| entry.kind == HomeShelfKind::Buttons)
            .collect();
        assert_eq!(buttons.len(), 2);
        assert_eq!(buttons[0].id, "act_0");
        assert!(
            matches!(buttons[0].destination, Some(HomeDestination::Section(ref id)) if id == "section_2")
        );
        assert!(matches!(
            buttons[1].destination,
            Some(HomeDestination::Library)
        ));
        assert_eq!(page.tracks[0].id, 8);
    }

    #[test]
    fn catalog_curator_banner_resolves_ids_and_embedded_curators() {
        let reply: CatalogReply = serde_json::from_value(serde_json::json!({
            "section": {"id":"home", "blocks":[
                {"id":"curators", "data_type":"curator", "layout":{"name":"banner"},
                 "curators_ids":[999, 42], "next_from":"more"},
                {"data_type":"curator_banner", "curators":[{"id":43,"name":"Джаз"}]},
                {"data_type":"curator_banner", "curators_ids":[999]}
            ]},
            "curators":[
                {"id":42,"name":"Музыка","is_followed":1,"photo":[
                    {"url":"https://example.com/small.jpg","width":100},
                    {"url":"https://example.com/large.jpg","width":900}
                ]}
            ]
        }))
        .unwrap();
        let page = reply.into_page(CatalogView::Home, None);
        assert_eq!(page.shelves.len(), 2);
        assert_eq!(page.shelves[0].kind, HomeShelfKind::CuratorBanner);
        assert_eq!(page.shelves[0].ids, ["42"]);
        assert_eq!(page.next[0].section, "curators");
        assert_eq!(page.next[0].start, "more");
        let first = &page.home_entries[0];
        assert_eq!(first.title, "Музыка");
        assert_eq!(first.cover_url(900), Some("https://example.com/large.jpg"));
        assert_eq!(first.buttons[0].label(), "Отписаться");
        assert_eq!(page.home_entries[1].buttons[0].label(), "Подписаться");
    }

    #[test]
    fn artist_page_builds_the_banner_block_with_buttons_like_artist_banner_control() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"artist_42","blocks":[
                {"id":"banner","data_type":"artist","artists_ids":["42"],"actions":[
                    {"block_id":"all-tracks","action":{"type":"play_audios_from_block"}},
                    {"action":{"type":"toggle_artist_subscription"},"is_following":0},
                    {"action":{"type":"open_section","target":"albums"},"title":"Альбомы"}
                ]},
                {"id":"top","data_type":"music_audios",
                 "layout":{"name":"triple_stacked_slider","title":"Популярные треки"},
                 "audios_ids":["1_2"]}
            ]},
            "artists":[{"id":"42","name":"Артист","photo":[
                {"url":"https://p/100.jpg","width":100},
                {"url":"https://p/600.jpg","width":600}
            ]}],
            "audios":[{"id":2,"owner_id":1,"title":"Трек","artist":"Артист","duration":100}]
        }))
        .unwrap();
        let page = reply.into_page(CatalogView::ArtistPage, None);
        assert_eq!(page.shelves[0].kind, HomeShelfKind::ArtistBanner);
        assert_eq!(page.shelves[0].ids, ["42"]);
        assert_eq!(page.shelves[1].kind, HomeShelfKind::Tracks);
        assert_eq!(page.shelves[1].title, "Популярные треки");
        assert_eq!(page.artists[0].name, "Артист");
        let banner = page
            .home_entries
            .iter()
            .find(|entry| entry.kind == HomeShelfKind::ArtistBanner)
            .unwrap();
        assert_eq!(banner.title, "Артист");
        assert_eq!(banner.cover_url(900), Some("https://p/600.jpg"));
        let labels: Vec<_> = banner.buttons.iter().map(|button| button.label()).collect();
        assert_eq!(labels, ["Слушать всё", "Подписаться", "Альбомы"]);
        assert_eq!(banner.buttons[0].block_id.as_deref(), Some("all-tracks"));
        assert_eq!(banner.buttons[1].block_id.as_deref(), Some("banner"));
        assert_eq!(banner.buttons[0].artist_id.as_deref(), Some("42"));
        assert!(matches!(
            banner.buttons[2].destination(),
            Some(HomeDestination::Section(ref id)) if id == "albums"
        ));
    }

    #[test]
    fn artist_track_list_reads_all_tracks_and_keeps_the_next_cursor() {
        let ids: Vec<_> = (1..=24).map(|id| format!("42_{id}")).collect();
        let audios: Vec<_> = (1..=24).rev().map(|id| json!({
            "id": id, "owner_id": 42, "title": format!("Трек {id}"), "artist":"Артист", "duration":100
        })).collect();
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"tracks","blocks":[
                {"id":"all","data_type":"music_audios","audios_ids":ids,"next_from":"page-2"},
                {"id":"albums","data_type":"music_playlists","playlists_ids":["42_1"],"next_from":"albums-2"}
            ]},
            "audios":audios,
            "playlists":[{"owner_id":42,"id":1,"title":"Альбом"}]
        })).unwrap();
        let page = reply.into_page(CatalogView::ArtistTracks, Some("tracks"));
        assert_eq!(page.tracks.len(), 24);
        assert_eq!(page.tracks[0].id, 1);
        assert_eq!(page.tracks[23].id, 24);
        assert!(page.rows.is_empty() && page.shelves.is_empty());
        assert_eq!(page.next.len(), 1);
        assert_eq!(page.next[0].start, "page-2");
    }

    #[test]
    fn artist_section_heading_owns_the_title_without_a_duplicate_shelf_label() {
        let reply: CatalogReply = serde_json::from_value(json!({
            "section":{"id":"artist","blocks":[
                {"id":"popular","data_type":"none","layout":{"title":"Популярное"},
                 "buttons":[{"section_id":"all-tracks"}]},
                {"data_type":"music_audios","audios_ids":["1_1"]},
                {"id":"releases","data_type":"none","layout":{"title":"Релизы"}},
                {"data_type":"music_playlists","layout":{"title":"Релизы"},"playlists_ids":["1_2"]},
                {"id":"other","data_type":"none","layout":{"title":"Ещё"}},
                {"data_type":"music_playlists","layout":{"title":"Отдельная полка"},"playlists_ids":["1_3"]}
            ]},
            "audios":[{"id":1,"owner_id":1,"artist":"Артист","title":"Трек","duration":100}],
            "playlists":[{"id":2,"owner_id":1,"title":"Альбом"},{"id":3,"owner_id":1,"title":"Сингл"}]
        })).unwrap();
        let page = reply.into_page(CatalogView::ArtistPage, None);
        assert_eq!(page.shelves[1].kind, HomeShelfKind::Tracks);
        assert!(page.shelves[1].title.is_empty());
        assert_eq!(page.shelves[3].kind, HomeShelfKind::Collections);
        assert!(page.shelves[3].title.is_empty());
        assert_eq!(page.shelves[5].title, "Отдельная полка");
        assert!(
            matches!(&page.home_entries[0].destination, Some(HomeDestination::Section(id)) if id == "all-tracks")
        );
    }

    #[test]
    fn reads_a_saved_playlist_with_its_original_owner() {
        let item: Playlist = serde_json::from_value(json!({
            "owner_id": 42, "id": 7, "title": "Альбом",
            "original": { "owner_id": -21, "playlist_id": 15, "access_key": "fixture" }
        }))
        .unwrap();
        assert!(!item.owned_by(42));
        assert!(!item.editable_by(42));
        let original = item.original.unwrap();
        assert_eq!((original.owner_id, original.id), (-21, 15));
    }

    #[test]
    fn accepts_shared_playlists_only_with_edit_permission() {
        for (owner, permissions, expected) in [
            (1, json!({"edit": true}), true),
            (42, json!({"edit": false}), false),
            (42, json!(null), true),
        ] {
            let item: Playlist = serde_json::from_value(json!({
                "owner_id": owner, "id": 7, "title": "Плейлист", "permissions": permissions
            }))
            .unwrap();
            assert_eq!(item.editable_by(42), expected);
        }
    }

    #[test]
    fn prefers_track_art_and_uses_small_images_in_the_list() {
        let mut track: Track = serde_json::from_value(json!({
            "id": 9, "owner_id": 42, "title": "Трек", "artist": "Исполнитель", "duration": 100,
            "thumb": {"photo_68": "track-small", "photo_270": "track-large"},
            "album": {"id": 7, "owner_id": 42, "thumb": {"photo_34": "album-small"}}
        }))
        .unwrap();
        assert_eq!(track.cover_url(false), Some("track-small"));
        assert_eq!(track.cover_url(true), Some("track-large"));
        track.thumb = None;
        assert_eq!(track.cover_url(false), Some("album-small"));
    }
}
