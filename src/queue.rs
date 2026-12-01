use crate::vk::Track;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Repeat {
    Shuffle,
    #[default]
    All,
    One,
}

impl Repeat {
    pub fn advance(self) -> Self {
        match self {
            Self::One => Self::All,
            Self::All => Self::Shuffle,
            Self::Shuffle => Self::One,
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Self::One => "RepeatOne",
            Self::All => "RepeatAll",
            Self::Shuffle => "Shuffle",
        }
    }

    pub fn from_setting(value: &str) -> Option<Self> {
        match value {
            "RepeatOne" => Some(Self::One),
            "RepeatAll" => Some(Self::All),
            "Shuffle" => Some(Self::Shuffle),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Cursor {
    Playing(usize),
    Removed(usize),
}

#[derive(Default)]
pub struct Queue {
    tracks: Vec<Track>,
    order: Vec<usize>,
    cursor: Option<Cursor>,
    mode: Repeat,
}

impl Queue {
    pub fn replace(&mut self, tracks: Vec<Track>, first: usize) -> Option<usize> {
        self.tracks = tracks;
        self.reorder(Some(first));
        self.position()
    }

    pub fn mode(&self) -> Repeat {
        self.mode
    }

    pub fn set_mode(&mut self, mode: Repeat) {
        if self.mode == mode {
            return;
        }
        let removed = matches!(self.cursor, Some(Cursor::Removed(_)));
        let index = if removed {
            self.next(false)
        } else {
            self.position()
        };
        let current = index.and_then(|position| self.order.get(position)).copied();
        self.mode = mode;
        self.reorder(current);
        if removed {
            self.cursor = self.position().map(Cursor::Removed);
        }
    }

    pub fn cycle_mode(&mut self) -> Repeat {
        let removed = matches!(self.cursor, Some(Cursor::Removed(_)));
        let index = if removed {
            self.next(false)
        } else {
            self.position()
        };
        let current = index.and_then(|position| self.order.get(position)).copied();
        self.mode = self.mode.advance();
        self.reorder(current);
        if removed {
            self.cursor = self.position().map(Cursor::Removed);
        }
        self.mode
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &Track> + ExactSizeIterator {
        self.order.iter().map(|&index| &self.tracks[index])
    }

    pub fn position(&self) -> Option<usize> {
        match self.cursor {
            Some(Cursor::Playing(position)) => Some(position),
            _ => None,
        }
    }

    pub fn select(&mut self, position: usize) -> Option<Track> {
        let index = *self.order.get(position)?;
        self.cursor = Some(Cursor::Playing(position));
        Some(self.tracks[index].clone())
    }

    pub fn remember_stream(&mut self, refreshed: &Track) {
        for track in &mut self.tracks {
            if (track.owner_id, track.id) == (refreshed.owner_id, refreshed.id) {
                track.url.clone_from(&refreshed.url);
            }
        }
    }

    pub fn next(&self, automatic: bool) -> Option<usize> {
        self.next_loaded(automatic)
            .or_else(|| (!self.order.is_empty() && self.cursor.is_some()).then_some(0))
    }

    pub fn next_loaded(&self, automatic: bool) -> Option<usize> {
        let next = match self.cursor? {
            Cursor::Removed(position) => position,
            Cursor::Playing(position) if automatic && self.mode == Repeat::One => position,
            Cursor::Playing(position) => position + 1,
        };
        (next < self.order.len()).then_some(next)
    }

    pub fn next_matching(
        &self,
        automatic: bool,
        wrap: bool,
        mut matches: impl FnMut(&Track) -> bool,
    ) -> Option<usize> {
        if automatic && self.mode == Repeat::One {
            if let Some(position) = self.position() {
                if matches(&self.tracks[self.order[position]]) {
                    return Some(position);
                }
            }
        }
        let start = if self.cursor.is_none() {
            0
        } else {
            self.next_loaded(false).unwrap_or(self.order.len())
        };
        (start..self.order.len())
            .chain(0..if wrap { start } else { 0 })
            .find(|&position| matches(&self.tracks[self.order[position]]))
    }

    pub fn append(&mut self, tracks: Vec<Track>) {
        let first_track = self.tracks.len();
        let first_position = self.order.len();
        self.tracks.extend(tracks);
        self.order.extend(first_track..self.tracks.len());
        if self.mode == Repeat::Shuffle {
            Self::shuffle(&mut self.order[first_position..]);
        }
    }

    pub fn previous(&self) -> Option<usize> {
        self.previous_loaded()
            .or_else(|| self.cursor.and_then(|_| self.order.len().checked_sub(1)))
    }

    pub fn previous_loaded(&self) -> Option<usize> {
        let (Cursor::Playing(position) | Cursor::Removed(position)) = self.cursor?;
        position.checked_sub(1)
    }

    pub fn remove(&mut self, track: &Track) -> usize {
        self.remove_matching(|item| item.owner_id == track.owner_id && item.id == track.id)
    }

    pub fn remove_matching(&mut self, matches: impl Fn(&Track) -> bool) -> usize {
        let mut kept = 0;
        let indices: Vec<_> = self
            .tracks
            .iter()
            .map(|item| {
                if matches(item) {
                    None
                } else {
                    let index = kept;
                    kept += 1;
                    Some(index)
                }
            })
            .collect();
        let removed = self.tracks.len() - kept;
        if removed == 0 {
            return 0;
        }
        self.tracks.retain(|item| !matches(item));
        if let Some(cursor) = self.cursor {
            let (Cursor::Playing(position) | Cursor::Removed(position)) = cursor;
            let new_position = self.order[..position]
                .iter()
                .filter(|&&index| indices[index].is_some())
                .count();
            let keeps_current =
                matches!(cursor, Cursor::Playing(_)) && indices[self.order[position]].is_some();
            self.cursor = if kept == 0 {
                None
            } else if keeps_current {
                Some(Cursor::Playing(new_position))
            } else {
                Some(Cursor::Removed(new_position))
            };
        }
        self.order.retain_mut(|index| {
            if let Some(mapped) = indices[*index] {
                *index = mapped;
                true
            } else {
                false
            }
        });
        removed
    }

    fn reorder(&mut self, current: Option<usize>) {
        self.order = (0..self.tracks.len()).collect();
        if self.mode == Repeat::Shuffle {
            let start = usize::from(current.is_some_and(|index| index < self.order.len()));
            if start == 1 {
                self.order.swap(0, current.unwrap());
            }
            Self::shuffle(&mut self.order[start..]);
        }
        self.cursor = current
            .and_then(|current| self.order.iter().position(|&index| index == current))
            .map(Cursor::Playing);
    }

    fn shuffle(order: &mut [usize]) {
        for end in (1..order.len()).rev() {
            let draw = uuid::Uuid::new_v4().as_u128() % (end + 1) as u128;
            order.swap(end, draw as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Queue, Repeat};
    use crate::vk::Track;

    #[test]
    fn repeat_cycle_matches_csharp_playback_mode_service() {
        let mut queue = Queue::default();
        assert_eq!(queue.cycle_mode(), Repeat::Shuffle);
        assert_eq!(queue.cycle_mode(), Repeat::One);
        assert_eq!(queue.cycle_mode(), Repeat::All);
    }

    #[test]
    fn a_refreshed_stream_is_used_when_returning_to_the_same_queue_track() {
        let mut queue = Queue::default();
        let expired = Track {
            owner_id: 3,
            id: 4,
            url: "expired".into(),
            ..Track::default()
        };
        let other = Track {
            owner_id: 8,
            ..expired.clone()
        };
        queue.replace(vec![expired.clone(), other], 1);
        queue.remember_stream(&Track {
            url: "fresh".into(),
            ..expired
        });
        assert_eq!(queue.position(), Some(1));
        assert_eq!(
            queue
                .entries()
                .map(|track| track.url.as_str())
                .collect::<Vec<_>>(),
            vec!["fresh", "expired"]
        );
    }

    #[test]
    fn removing_confirmed_tracks_keeps_the_unconfirmed_rows_and_the_next_track() {
        let mut queue = Queue::default();
        let tracks = (1..=5)
            .map(|id| Track {
                owner_id: 3,
                id,
                ..Track::default()
            })
            .collect();
        queue.replace(tracks, 1);
        assert_eq!(
            queue.remove_matching(|track| matches!(track.id, 1 | 2 | 4)),
            3
        );
        assert_eq!(
            queue.entries().map(|track| track.id).collect::<Vec<_>>(),
            vec![3, 5]
        );
        assert_eq!(queue.position(), None);
        assert_eq!(queue.next_loaded(false), Some(0));
        assert_eq!(queue.select(0).unwrap().id, 3);
    }

    #[test]
    fn repeat_one_applies_only_to_automatic_advance() {
        let mut queue = Queue::default();
        queue.replace(vec![Track::default(); 3], 1);
        assert_eq!(queue.cycle_mode(), Repeat::Shuffle);
        assert_eq!(queue.cycle_mode(), Repeat::One);
        assert_eq!(queue.next(true), Some(1));
        assert_eq!(queue.next(false), Some(2));
        assert_eq!(queue.cycle_mode(), Repeat::All);
    }

    #[test]
    fn skips_blocked_tracks_across_pages_and_repeat_modes() {
        let track = |artist: &str| Track {
            artist: artist.into(),
            ..Track::default()
        };
        let mut queue = Queue::default();
        queue.replace(vec![track("A"), track("B"), track("B")], 1);
        queue.set_mode(Repeat::One);
        let allowed = |track: &Track| track.artist != "B";
        assert_eq!(queue.next_matching(true, false, allowed), None);
        queue.append(vec![track("B"), track("C")]);
        assert_eq!(queue.next_matching(true, false, allowed), Some(4));
        queue.select(4);
        assert_eq!(queue.next_matching(true, true, allowed), Some(4));
        assert_eq!(queue.next_matching(false, true, allowed), Some(0));
        assert_eq!(queue.next_matching(false, true, |_| false), None);
        assert_eq!(queue.position(), Some(4));
        assert_eq!(queue.entries().count(), 5);
    }

    #[test]
    fn append_advances_without_reordering_already_loaded_tracks() {
        let mut queue = Queue::default();
        queue.set_mode(Repeat::Shuffle);
        let tracks = (1..=2)
            .map(|id| Track {
                id,
                ..Track::default()
            })
            .collect();
        queue.replace(tracks, 0);
        queue.select(1);
        assert_eq!(queue.next_loaded(false), None);
        let previous: Vec<_> = queue.entries().map(|track| track.id).collect();
        let tracks = (3..=4)
            .map(|id| Track {
                id,
                ..Track::default()
            })
            .collect();
        queue.append(tracks);
        assert_eq!(queue.position(), Some(1));
        assert_eq!(
            queue
                .entries()
                .take(2)
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            previous
        );
        assert_eq!(queue.next_loaded(true), Some(2));
        assert!(queue.select(2).unwrap().id >= 3);
        queue.select(3);
        assert_eq!(queue.next_loaded(true), None);
        assert_eq!(queue.next(true), Some(0));
    }

    #[test]
    fn playback_mode_setting_round_trips() {
        assert_eq!(Repeat::from_setting("RepeatOne"), Some(Repeat::One));
        assert_eq!(Repeat::from_setting("RepeatAll"), Some(Repeat::All));
        assert_eq!(Repeat::from_setting("Shuffle"), Some(Repeat::Shuffle));
        assert_eq!(Repeat::from_setting("bogus"), None);
        assert_eq!(Repeat::One.as_setting(), "RepeatOne");
        assert_eq!(Repeat::All.as_setting(), "RepeatAll");
        assert_eq!(Repeat::Shuffle.as_setting(), "Shuffle");
    }

    #[test]
    fn shuffle_preserves_the_active_track_and_every_queue_entry() {
        let mut queue = Queue::default();
        queue.replace(
            (0..10)
                .map(|id| Track {
                    id,
                    ..Track::default()
                })
                .collect(),
            6,
        );
        queue.cycle_mode();
        assert_eq!(queue.select(0).unwrap().id, 6);
        let mut ids = queue.entries().map(|track| track.id).collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn removing_the_playing_track_advances_to_its_successor() {
        let tracks: Vec<_> = (1..=4)
            .map(|id| Track {
                id,
                owner_id: 42,
                ..Track::default()
            })
            .collect();
        let mut queue = Queue::default();
        queue.replace(tracks.clone(), 2);
        queue.remove(&tracks[0]);
        assert_eq!(queue.position(), Some(1));
        queue.remove(&tracks[2]);
        assert_eq!(queue.position(), None);
        assert_eq!(queue.previous(), Some(0));
        assert_eq!(queue.next(true), Some(1));
        assert_eq!(queue.select(1).unwrap().id, 4);
        queue.remove(&tracks[3]);
        assert_eq!(queue.next(true), Some(0));
        queue.remove(&tracks[1]);
        assert_eq!(queue.next(true), None);
    }
}
