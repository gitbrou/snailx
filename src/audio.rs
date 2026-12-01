use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use windows::core::{IInspectable, HSTRING};
use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::Core::MediaSource;
use windows::Media::MediaPlaybackType;
use windows::Media::Playback::{
    MediaCommandEnablingRule, MediaPlaybackCommandManager,
    MediaPlaybackCommandManagerNextReceivedEventArgs,
    MediaPlaybackCommandManagerPauseReceivedEventArgs,
    MediaPlaybackCommandManagerPlayReceivedEventArgs,
    MediaPlaybackCommandManagerPreviousReceivedEventArgs, MediaPlaybackItem, MediaPlaybackState,
    MediaPlayer, MediaPlayerFailedEventArgs,
};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_SINGLETHREADED};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Active = 0,
    Finished = 1,
    Failed = 2,
}

#[derive(Clone, Copy)]
pub enum MediaAction {
    Next,
    Previous,
    Play,
    Pause,
}

struct Apartment;

impl Apartment {
    fn new() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED) }
            .context("Не удалось запустить Windows Media")?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

struct Playback {
    player: MediaPlayer,
    status: Arc<AtomicU8>,
    failure: Arc<AtomicI32>,
    paused: bool,
    _apartment: Apartment,
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.player.Close();
    }
}

#[derive(Default)]
pub struct Audio {
    playback: Option<Playback>,
}

impl Audio {
    pub fn play(
        &mut self,
        uri: &str,
        volume: f32,
        title: &str,
        artist: &str,
        dispatch: impl Fn(MediaAction) + Clone + Send + 'static,
    ) -> Result<()> {
        let apartment = Apartment::new()?;
        let source = MediaSource::CreateFromUri(&Uri::CreateUri(&HSTRING::from(uri))?)
            .context("Windows не смогла открыть источник аудио")?;
        let player = MediaPlayer::new().context("Не удалось создать системный плеер")?;
        let _ = connect_media_commands(&player, dispatch);
        let item = MediaPlaybackItem::Create(&source)?;
        if let Ok(display) = item.GetDisplayProperties() {
            let _ = display.SetType(MediaPlaybackType::Music);
            if let Ok(music) = display.MusicProperties() {
                let _ = music.SetTitle(&HSTRING::from(title));
                let _ = music.SetArtist(&HSTRING::from(artist));
            }
            let _ = item.ApplyDisplayProperties(&display);
        }
        let playback = Playback {
            player,
            status: Arc::new(AtomicU8::new(Status::Active as u8)),
            failure: Arc::new(AtomicI32::new(0)),
            paused: false,
            _apartment: apartment,
        };
        let finished = playback.status.clone();
        playback
            .player
            .MediaEnded(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
                move |_, _| {
                    finished.store(Status::Finished as u8, Ordering::Relaxed);
                    Ok(())
                },
            ))?;
        let failed = playback.status.clone();
        let failure = playback.failure.clone();
        playback.player.MediaFailed(
            &TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(move |_, args| {
                if let Some(code) = args.as_ref().and_then(|args| args.ExtendedErrorCode().ok()) {
                    failure.store(code.0, Ordering::Relaxed);
                }
                failed.store(Status::Failed as u8, Ordering::Release);
                Ok(())
            }),
        )?;
        playback
            .player
            .SetVolume(f64::from(volume.clamp(0.0, 1.0)))?;
        playback.player.SetSource(&item)?;
        playback
            .player
            .Play()
            .context("Не удалось начать воспроизведение")?;
        self.playback = Some(playback);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.playback = None;
    }

    pub fn toggle_pause(&mut self) -> Result<bool> {
        let Some(playback) = &mut self.playback else {
            return Ok(false);
        };
        if playback.paused {
            playback.player.Play()?;
        } else {
            playback.player.Pause()?;
        }
        playback.paused = !playback.paused;
        Ok(!playback.paused)
    }

    pub fn seek(&self, position: Duration) -> Result<()> {
        if let Some(playback) = &self.playback {
            let session = playback.player.PlaybackSession()?;
            ensure!(session.CanSeek()?, "Перемотка этого потока пока недоступна");
            let ticks = i64::try_from(position.as_nanos() / 100)?;
            session.SetPosition(TimeSpan { Duration: ticks })?;
        }
        Ok(())
    }

    pub fn set_volume(&self, volume: f32) {
        if let Some(playback) = &self.playback {
            let _ = playback.player.SetVolume(f64::from(volume.clamp(0.0, 1.0)));
        }
    }

    pub fn position_sample(&self) -> (Duration, bool) {
        let Some(session) = self
            .playback
            .as_ref()
            .and_then(|playback| playback.player.PlaybackSession().ok())
        else {
            return (Duration::ZERO, false);
        };
        let Ok(position) = session.Position() else {
            return (Duration::ZERO, false);
        };
        let ticks = position.Duration.max(0) as u64;
        let position = Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100);
        let advancing = session
            .PlaybackState()
            .is_ok_and(|state| state == MediaPlaybackState::Playing);
        (position, advancing)
    }

    #[cfg(test)]
    pub fn position(&self) -> Duration {
        self.position_sample().0
    }

    pub fn status(&self) -> Status {
        match self
            .playback
            .as_ref()
            .map(|playback| playback.status.load(Ordering::Acquire))
        {
            Some(1) => Status::Finished,
            Some(2) => Status::Failed,
            _ => Status::Active,
        }
    }

    pub fn failure(&self) -> Option<u32> {
        self.playback
            .as_ref()
            .map(|playback| playback.failure.load(Ordering::Relaxed) as u32)
            .filter(|&code| code != 0)
    }
}

fn connect_media_commands(
    player: &MediaPlayer,
    dispatch: impl Fn(MediaAction) + Clone + Send + 'static,
) -> Result<()> {
    let commands = player.CommandManager()?;
    commands.SetIsEnabled(true)?;
    commands
        .NextBehavior()?
        .SetEnablingRule(MediaCommandEnablingRule::Always)?;
    commands
        .PreviousBehavior()?
        .SetEnablingRule(MediaCommandEnablingRule::Always)?;
    let next = dispatch.clone();
    commands.NextReceived(&TypedEventHandler::<
        MediaPlaybackCommandManager,
        MediaPlaybackCommandManagerNextReceivedEventArgs,
    >::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            args.SetHandled(true)?;
        }
        next(MediaAction::Next);
        Ok(())
    }))?;
    let previous = dispatch.clone();
    commands.PreviousReceived(&TypedEventHandler::<
        MediaPlaybackCommandManager,
        MediaPlaybackCommandManagerPreviousReceivedEventArgs,
    >::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            args.SetHandled(true)?;
        }
        previous(MediaAction::Previous);
        Ok(())
    }))?;
    let play = dispatch.clone();
    commands.PlayReceived(&TypedEventHandler::<
        MediaPlaybackCommandManager,
        MediaPlaybackCommandManagerPlayReceivedEventArgs,
    >::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            args.SetHandled(true)?;
        }
        play(MediaAction::Play);
        Ok(())
    }))?;
    commands.PauseReceived(&TypedEventHandler::<
        MediaPlaybackCommandManager,
        MediaPlaybackCommandManagerPauseReceivedEventArgs,
    >::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            args.SetHandled(true)?;
        }
        dispatch(MediaAction::Pause);
        Ok(())
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, MSG, PM_REMOVE};

    #[test]
    #[ignore = "requires the Windows media runtime and an audio endpoint"]
    fn windows_plays_local_wave_to_the_end() {
        let path = std::env::temp_dir().join(format!("snailx-test-{}.wav", uuid::Uuid::new_v4()));
        let mut wave = b"RIFF\x24\x1f\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x00\x1f\0\0".to_vec();
        wave.extend(std::iter::repeat_n(128, 7936));
        std::fs::write(&path, wave).unwrap();
        let url = reqwest::Url::from_file_path(&path).unwrap();
        let result = play_to_end(url.as_str());
        let _ = std::fs::remove_file(path);
        result.unwrap();
    }

    #[test]
    #[ignore = "requires MUSICM_TEST_STREAM to point to a short audio HLS stream"]
    fn windows_plays_hls_to_the_end() {
        let url = std::env::var("MUSICM_TEST_STREAM").unwrap();
        play_to_end(&url).unwrap();
    }

    fn play_to_end(url: &str) -> anyhow::Result<()> {
        let mut audio = super::Audio::default();
        audio.play(url, 0.0, "Snail X audio check", "", |_| {})?;
        let manager = audio.playback.as_ref().unwrap().player.CommandManager()?;
        assert_eq!(
            manager.NextBehavior()?.EnablingRule()?,
            super::MediaCommandEnablingRule::Always
        );
        assert_eq!(
            manager.PreviousBehavior()?.EnablingRule()?,
            super::MediaCommandEnablingRule::Always
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while audio.status() == super::Status::Active && Instant::now() < deadline {
            let mut message = MSG::default();
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = audio.status();
        let position = audio.position();
        let failure = audio.failure();
        audio.stop();
        anyhow::ensure!(
            status == super::Status::Finished,
            "Windows playback stopped at {position:?} with {status:?}, HRESULT {failure:08X?}"
        );
        Ok(())
    }
}
