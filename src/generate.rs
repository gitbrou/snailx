use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::vk::{ApiError, Page, Playlist, PlaylistDraft, Track, Vk};

const TRACK_LIMIT: usize = 1_000;
const REQUEST_INTERVAL: Duration = Duration::from_millis(350);
const WRITE_BATCH_SIZE: usize = 100;
const READ_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

const COLLECTING: u8 = 0;
const CANCELLED: u8 = 1;
const CREATING: u8 = 2;

#[derive(Default)]
pub struct Generation(AtomicU8);

impl Generation {
    pub fn collecting(&self) -> bool {
        self.0.load(Ordering::Relaxed) == COLLECTING
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) == CANCELLED
    }

    pub fn cancel(&self) -> bool {
        self.0
            .compare_exchange(COLLECTING, CANCELLED, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    fn check(&self) -> Result<()> {
        if self.cancelled() {
            bail!("Генерация отменена");
        }
        Ok(())
    }

    fn begin_creating(&self) -> Result<()> {
        self.0
            .compare_exchange(COLLECTING, CREATING, Ordering::Relaxed, Ordering::Relaxed)
            .map_err(|_| anyhow::anyhow!("Генерация отменена"))?;
        Ok(())
    }
}

pub enum Source {
    Library,
    Playlist(Playlist),
}

pub struct CreatedPlaylist {
    pub playlist: Playlist,
    pub notice: Option<String>,
}

impl Source {
    pub fn run(
        self,
        vk: &Vk,
        owner: i64,
        draft: PlaylistDraft,
        depth: usize,
        generation: &Generation,
        mut progress: impl FnMut(String),
    ) -> Result<CreatedPlaylist> {
        progress("Загружаем исходные треки…".into());
        let source = load_source(depth, generation, |offset| {
            retry_read(generation, &READ_RETRY_DELAYS, || match &self {
                Self::Library => vk.library(owner, offset),
                Self::Playlist(playlist) => {
                    let mut page = vk.playlist(playlist, offset)?;
                    if offset == 0 && !page.items.is_empty() {
                        page.count = page.count.max(playlist.count);
                    }
                    Ok(page)
                }
            })
        })?;
        if source.is_empty() {
            bail!("В источнике нет треков для генерации");
        }
        let total = source.len();
        let mut next_request = Instant::now();
        let ids = rank_recommendations(source, |track, index| {
            generation.check()?;
            if index % 5 == 0 {
                progress(format!("Собираем рекомендации · {index} из {total}"));
            }
            std::thread::sleep(next_request.saturating_duration_since(Instant::now()));
            generation.check()?;
            next_request = Instant::now() + REQUEST_INTERVAL;
            retry_read(generation, &READ_RETRY_DELAYS, || {
                vk.playlist_recommendations(track)
            })
            .with_context(|| {
                format!(
                    "Не удалось получить рекомендации для трека {} из {total}",
                    index + 1
                )
            })
        })?;
        if ids.is_empty() {
            bail!("VK не вернул новых рекомендаций для этих треков");
        }
        generation.begin_creating()?;
        progress("Создаём плейлист в VK…".into());
        let playlist = vk.save_playlist(owner, None, draft, &[])
            .map_err(|error| {
                let reason = failure_reason(&error);
                if error.downcast_ref::<ApiError>().is_some() {
                    anyhow::anyhow!("Не удалось создать плейлист. {reason}")
                } else {
                    anyhow::anyhow!("VK не подтвердил создание плейлиста. {reason} Проверьте «Мои плейлисты» перед повтором.")
                }
            })?
            .context("VK не подтвердил создание плейлиста. Проверьте «Мои плейлисты» перед повтором.")?;
        let mut next_write = Instant::now() + REQUEST_INTERVAL;
        let notice = fill_playlist(
            &ids,
            |batch| {
                std::thread::sleep(next_write.saturating_duration_since(Instant::now()));
                next_write = Instant::now() + REQUEST_INTERVAL;
                vk.add_to_playlist(&playlist, batch)
            },
            progress,
        );
        Ok(CreatedPlaylist { playlist, notice })
    }
}

fn fill_playlist(
    ids: &[String],
    mut add: impl FnMut(&[String]) -> Result<usize>,
    mut progress: impl FnMut(String),
) -> Option<String> {
    let total = ids.len();
    let mut confirmed = 0;
    for batch in ids.chunks(WRITE_BATCH_SIZE) {
        progress(format!("Добавляем треки · {confirmed} из {total}"));
        match add(batch) {
            Ok(count) => confirmed += count,
            Err(error) => return Some(format!(
                "VK подтвердил добавление {confirmed} из {total} треков. {} Откройте список треков для проверки.",
                failure_reason(&error),
            )),
        }
    }
    (confirmed < total).then(|| format!("VK подтвердил добавление {confirmed} из {total} треков."))
}

fn retry_read<T>(
    generation: &Generation,
    delays: &[Duration],
    mut fetch: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut delays = delays.iter();
    loop {
        generation.check()?;
        match fetch() {
            Err(error) if transient(&error) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                let until = Instant::now() + *delay;
                while Instant::now() < until {
                    generation.check()?;
                    std::thread::sleep(
                        until
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(100)),
                    );
                }
            }
            result => return result,
        }
    }
}

fn transient(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ApiError>()
        .is_some_and(ApiError::transient)
        || error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
            error.is_timeout()
                || error.is_connect()
                || error.is_request()
                || error.is_body()
                || error
                    .status()
                    .is_some_and(|status| status.as_u16() == 429 || status.is_server_error())
        })
}

fn failure_reason(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        if let Some(status) = error.status() {
            return format!("VK вернул HTTP {}.", status.as_u16());
        }
        if error.is_timeout() {
            return "VK не ответил вовремя.".into();
        }
        if !error.is_decode() {
            return "Соединение с VK прервалось.".into();
        }
    }
    format!("{error:#}")
}

pub fn error_message(error: &anyhow::Error) -> String {
    if error
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|cause| !cause.is_decode())
    {
        format!("{error}. {}", failure_reason(error))
    } else {
        format!("{error:#}")
    }
}

fn load_source(
    depth: usize,
    generation: &Generation,
    mut fetch: impl FnMut(usize) -> Result<Page<Track>>,
) -> Result<Vec<Track>> {
    generation.check()?;
    let first = fetch(0).context("Не удалось загрузить исходные треки")?;
    if first.items.is_empty() && first.count > 0 {
        bail!("VK вернул пустую первую страницу исходного списка");
    }
    let available = first
        .count
        .max(first.items.len() as u64)
        .min(TRACK_LIMIT as u64) as usize;
    let needed = available.min((available * depth.clamp(1, 100) / 100).max(200));
    let mut tracks = first.items;
    while tracks.len() < needed {
        generation.check()?;
        let page = fetch(tracks.len()).context("Не удалось загрузить следующую страницу")?;
        if page.items.is_empty() {
            if page.count > tracks.len() as u64 {
                bail!("VK вернул пустую страницу до конца исходного списка");
            }
            break;
        }
        tracks.extend(page.items);
    }
    tracks.truncate(needed);
    let mut seen = HashSet::new();
    tracks.retain(|track| track.id > 0 && track.owner_id != 0 && seen.insert(track_key(track)));
    Ok(tracks)
}

fn track_key(track: &Track) -> (i64, i64) {
    (track.owner_id, track.id)
}

fn recommendation_key(track: &Track) -> (i64, i64) {
    track
        .release_audio_id
        .as_deref()
        .and_then(|id| id.split_once('_'))
        .and_then(|(owner, id)| Some((owner.parse::<i64>().ok()?, id.parse::<i64>().ok()?)))
        .filter(|(owner, id)| *owner != 0 && *id > 0)
        .unwrap_or_else(|| track_key(track))
}

fn rank_recommendations(
    source: Vec<Track>,
    mut fetch: impl FnMut(&Track, usize) -> Result<Vec<Track>>,
) -> Result<Vec<String>> {
    let excluded: HashSet<_> = source
        .iter()
        .flat_map(|track| [track_key(track), recommendation_key(track)])
        .collect();
    let mut scores = HashMap::new();
    let mut order = 0;
    for (index, track) in source.iter().enumerate() {
        let mut seen = HashSet::new();
        for candidate in fetch(track, index)? {
            let key = recommendation_key(&candidate);
            if key.0 == 0
                || key.1 <= 0
                || excluded.contains(&key)
                || excluded.contains(&track_key(&candidate))
                || !seen.insert(key)
            {
                continue;
            }
            let (score, _) = scores.entry(key).or_insert((0u16, order));
            *score += 1;
            order += 1;
        }
    }
    let mut ranked: Vec<_> = scores.into_iter().collect();
    ranked.sort_unstable_by_key(|&(_, (score, order))| (std::cmp::Reverse(score), order));
    Ok(ranked
        .into_iter()
        .take(TRACK_LIMIT)
        .map(|((owner, id), _)| format!("{owner}_{id}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_confirmed_tracks_and_does_not_replay_an_uncertain_write() {
        let ids: Vec<_> = (0..250).map(|id| format!("7_{id}")).collect();
        let mut sizes = Vec::new();
        let notice = fill_playlist(
            &ids,
            |batch| {
                sizes.push(batch.len());
                if sizes.len() == 1 {
                    Ok(batch.len())
                } else {
                    bail!("Тестовый обрыв")
                }
            },
            |_| {},
        );
        assert_eq!(sizes, [100, 100]);
        let notice = notice.unwrap();
        assert!(notice.contains("100 из 250"));
        assert!(notice.contains("Тестовый обрыв"));
    }

    #[test]
    fn retries_temporary_read_failures_without_retrying_api_rejections() {
        let run = Generation::default();
        let mut attempts = 0;
        let result = retry_read(&run, &[Duration::ZERO; 2], || {
            attempts += 1;
            let error = serde_json::from_str::<ApiError>(r#"{"error_code":6,"error_msg":"rate"}"#)?;
            if attempts < 3 {
                Err(error.into())
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts, 3);
        attempts = 0;
        let result = retry_read(&run, &[Duration::ZERO; 2], || -> Result<()> {
            attempts += 1;
            Err(
                serde_json::from_str::<ApiError>(r#"{"error_code":15,"error_msg":"denied"}"#)?
                    .into(),
            )
        });
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn ranks_by_distinct_source_votes_and_excludes_originals_and_aliases() {
        let track = |id, release: Option<&str>| Track {
            id,
            owner_id: 7,
            release_audio_id: release.map(str::to_owned),
            ..Track::default()
        };
        let source = vec![track(1, Some("-8_10")), track(2, None)];
        let ids = rank_recommendations(source, |_, index| {
            Ok(if index == 0 {
                vec![
                    track(3, None),
                    track(3, None),
                    track(1, None),
                    track(10, Some("-8_10")),
                    track(4, None),
                    track(5, None),
                ]
            } else {
                vec![track(5, Some("7_4")), track(7, None)]
            })
        })
        .unwrap();
        assert_eq!(ids, ["7_4", "7_3", "7_5", "7_7"]);
    }

    #[test]
    fn uses_source_depth_and_stops_before_creating_after_cancellation() {
        let generation = Generation::default();
        let mut offsets = Vec::new();
        let tracks = load_source(50, &generation, |offset| {
            offsets.push(offset);
            Ok(Page {
                count: 800,
                items: (1..=150)
                    .map(|id| Track {
                        id: offset as i64 + id,
                        owner_id: 7,
                        ..Track::default()
                    })
                    .collect(),
            })
        })
        .unwrap();
        assert_eq!(offsets, [0, 150, 300]);
        assert_eq!(tracks.len(), 400);
        assert!(generation.cancel());
        assert!(generation.begin_creating().is_err());
        let creating = Generation::default();
        creating.begin_creating().unwrap();
        assert!(!creating.cancel());
    }
}
