use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::vk::Track;

const RECENT_LIMIT: usize = 200;
type TrackKey = (i64, i64);

fn track_key(track: &Track) -> TrackKey {
    (track.owner_id, track.id)
}

fn release_key(track: &Track) -> TrackKey {
    track
        .release_audio_id
        .as_deref()
        .and_then(|release| release.split_once('_'))
        .and_then(|(owner, id)| Some((owner.parse::<i64>().ok()?, id.parse::<i64>().ok()?)))
        .filter(|(owner, id)| *owner != 0 && *id > 0)
        .unwrap_or_else(|| track_key(track))
}

#[derive(Default)]
pub struct Recent(HashMap<TrackKey, usize>);

impl Recent {
    pub fn from_queue<'a>(newest_first: impl Iterator<Item = &'a Track>) -> Self {
        let mut history = HashMap::new();
        for (age, track) in newest_first.take(RECENT_LIMIT).enumerate() {
            for key in [track_key(track), release_key(track)] {
                history.entry(key).or_insert(age);
            }
        }
        Self(history)
    }

    fn age(&self, track: &Track) -> Option<usize> {
        self.0
            .get(&track_key(track))
            .into_iter()
            .chain(self.0.get(&release_key(track)))
            .copied()
            .min()
    }
}

pub fn load(
    append: bool,
    own_music: bool,
    recent: &Recent,
    mut allowed: impl FnMut(&Track) -> bool,
    mut fetch: impl FnMut(bool) -> Result<Vec<Track>>,
) -> Result<Vec<Track>> {
    let mut repeats = Vec::new();
    let mut received = false;
    let mut last_error = None;
    for continuation in [append, true, false] {
        let tracks = match fetch(continuation) {
            Ok(tracks) => tracks,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        received = true;
        let mut distinct = HashSet::new();
        let mut fresh = Vec::new();
        for track in tracks.into_iter().filter(&mut allowed) {
            let keys = [track_key(&track), release_key(&track)];
            if keys.iter().any(|key| distinct.contains(key)) {
                continue;
            }
            distinct.extend(keys);
            if let Some(age) = recent.age(&track) {
                if own_music {
                    repeats.push((age, track));
                }
            } else {
                fresh.push(track);
            }
        }
        if !fresh.is_empty() {
            return Ok(fresh);
        }
    }
    if !received {
        if let Some(error) = last_error {
            return Err(error);
        }
    }
    // A personal mix can exhaust its catalog. Reuse its oldest candidates first.
    repeats.sort_by_key(|(age, _)| std::cmp::Reverse(*age));
    let mut distinct = HashSet::new();
    Ok(repeats
        .into_iter()
        .map(|(_, track)| track)
        .filter(|track| {
            let keys = [track_key(track), release_key(track)];
            if keys.iter().any(|key| distinct.contains(key)) {
                return false;
            }
            distinct.extend(keys);
            true
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64) -> Track {
        Track {
            id,
            owner_id: 7,
            ..Track::default()
        }
    }

    #[test]
    fn continues_after_empty_and_duplicate_pages_and_reseeds_the_mix() {
        let history = [track(2), track(1)];
        let recent = Recent::from_queue(history.iter());
        let mut calls = Vec::new();
        let tracks = load(
            true,
            false,
            &recent,
            |track| track.id != 4,
            |append| {
                calls.push(append);
                Ok(match calls.len() {
                    1 => Vec::new(),
                    2 => vec![track(2), track(4)],
                    _ => vec![track(1), track(3), track(3)],
                })
            },
        )
        .unwrap();
        assert_eq!(calls, [true, true, false]);
        assert_eq!(tracks.iter().map(|track| track.id).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn a_small_personal_mix_reuses_the_least_recent_tracks_first() {
        let history = [track(3), track(2), track(1)];
        let recent = Recent::from_queue(history.iter());
        let tracks = load(
            true,
            true,
            &recent,
            |_| true,
            |_| Ok(vec![track(3), track(1), track(2)]),
        )
        .unwrap();
        assert_eq!(
            tracks.iter().map(|track| track.id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn another_copy_of_the_same_release_is_a_repeat() {
        let history = [Track {
            release_audio_id: Some("7_1".into()),
            ..track(2)
        }];
        let recent = Recent::from_queue(history.iter());
        assert!(load(true, false, &recent, |_| true, |_| Ok(vec![track(1)]))
            .unwrap()
            .is_empty());
    }
}
