use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Storage::FileSystem::MoveFileW;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH,
};

use crate::vk::{Page, Playlist, Track, Vk};

const CANCELLED: HRESULT = HRESULT(0x8007_04c7u32 as i32);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn pick_folder(owner: Option<HWND>) -> Result<Option<PathBuf>> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
        )?;
        dialog.SetTitle(windows::core::w!("Куда скачать трек"))?;
        if let Err(error) = dialog.Show(owner) {
            return if error.code() == CANCELLED {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        let selected = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(selected.as_wide()));
        CoTaskMemFree(Some(selected.0.cast()));
        Ok(Some(path))
    }
}

enum Outcome {
    Saved(PathBuf),
    Exists(PathBuf),
}

pub enum Source {
    Track(Track),
    Playlist(Playlist),
    Selected(Vec<Track>),
}

#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    paused: Mutex<bool>,
    changed: Condvar,
}

impl Control {
    pub fn cancel(&self) {
        let guard = self.paused.lock().unwrap();
        self.cancelled.store(true, Ordering::Relaxed);
        drop(guard);
        self.changed.notify_all();
    }

    pub fn toggle_pause(&self) -> bool {
        let mut paused = self.paused.lock().unwrap();
        *paused = !*paused;
        let is_paused = *paused;
        drop(paused);
        self.changed.notify_all();
        is_paused
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn wait_until_ready(&self) -> bool {
        let paused = self.paused.lock().unwrap();
        let _guard = self
            .changed
            .wait_while(paused, |paused| *paused && !self.is_cancelled())
            .unwrap();
        !self.is_cancelled()
    }
}

impl Source {
    pub fn can_pause(&self) -> bool {
        !matches!(self, Self::Track(_))
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Track(track) => &track.title,
            Self::Playlist(playlist) => &playlist.title,
            Self::Selected(_) => "Выбранные треки",
        }
    }

    pub fn run(
        self,
        vk: &Vk,
        folder: &Path,
        control: &Control,
        update: impl FnMut(String),
    ) -> Result<String> {
        if !control.wait_until_ready() {
            return Ok("Скачивание отменено".into());
        }
        if !folder.is_dir() {
            bail!("Папка для скачивания недоступна");
        }
        match self {
            Self::Track(track) => {
                let result = save(
                    &track,
                    &file_name(&track),
                    folder,
                    None,
                    &control.cancelled,
                    || resolve_url(vk, &track),
                );
                if control.is_cancelled() && result.is_err() {
                    return Ok("Скачивание отменено".into());
                }
                Ok(match result? {
                    Outcome::Saved(path) => format!("Скачано: {}", path.display()),
                    Outcome::Exists(path) => format!("Файл уже есть: {}", path.display()),
                })
            }
            Self::Playlist(playlist) => {
                let name = safe_name(&playlist.title, "Плейлист");
                let target = folder.join(name);
                fs::create_dir_all(&target).context("Не удалось создать папку плейлиста")?;
                save_batch(
                    vk,
                    &playlist.title,
                    &target,
                    control,
                    |offset| {
                        let mut page = vk
                            .playlist(&playlist, offset)
                            .context("Не удалось загрузить страницу плейлиста")?;
                        if offset == 0 && !page.items.is_empty() {
                            page.count = page.count.max(playlist.count);
                        }
                        Ok(page)
                    },
                    update,
                )
            }
            Self::Selected(mut tracks) => {
                let count = tracks.len() as u64;
                save_batch(
                    vk,
                    "Выбранные треки",
                    folder,
                    control,
                    |_| {
                        Ok(Page {
                            count,
                            items: std::mem::take(&mut tracks),
                        })
                    },
                    update,
                )
            }
        }
    }
}

fn save_batch(
    vk: &Vk,
    title: &str,
    folder: &Path,
    control: &Control,
    fetch: impl FnMut(usize) -> Result<Page<Track>>,
    mut update: impl FnMut(String),
) -> Result<String> {
    let ffmpeg = ffmpeg_path()?;
    let mut counts = BatchCounts::default();
    let mut names = HashMap::new();
    let result = save_pages(
        control,
        &mut counts,
        fetch,
        |track| {
            let name = batch_track_name(&mut names, track);
            save(
                track,
                &name,
                folder,
                Some(&ffmpeg),
                &control.cancelled,
                || resolve_url(vk, track),
            )
        },
        |counts, total| update(format!("«{title}» — {} из {total}", counts.processed())),
    );
    let status = if control.is_cancelled() {
        "Скачивание отменено"
    } else if result.is_err() {
        "Не удалось загрузить список треков"
    } else if counts.processed() == 0 {
        return Ok("Нет треков для скачивания".into());
    } else {
        "Скачивание завершено"
    };
    Ok(format!(
        "{status} · скачано {}, уже есть {}, с ошибкой {} · {}",
        counts.saved,
        counts.existing,
        counts.failed,
        folder.display(),
    ))
}

#[derive(Default)]
struct BatchCounts {
    saved: usize,
    existing: usize,
    failed: usize,
}

impl BatchCounts {
    fn processed(&self) -> usize {
        self.saved + self.existing + self.failed
    }
}

fn save_pages(
    control: &Control,
    counts: &mut BatchCounts,
    mut fetch: impl FnMut(usize) -> Result<Page<Track>>,
    mut save: impl FnMut(&Track) -> Result<Outcome>,
    mut update: impl FnMut(&BatchCounts, u64),
) -> Result<()> {
    let mut offset = 0;
    let mut expected = u64::MAX;
    while (offset as u64) < expected && control.wait_until_ready() {
        let page = fetch(offset)?;
        if page.items.is_empty() {
            if (offset as u64) < page.count {
                bail!("VK вернул пустую страницу до конца плейлиста");
            }
            break;
        }
        expected = expected.min(page.count.max(offset as u64 + page.items.len() as u64));
        let batch_size = (expected - offset as u64).min(page.items.len() as u64) as usize;
        offset += batch_size;
        update(counts, expected);
        for track in page.items.into_iter().take(batch_size) {
            if !control.wait_until_ready() {
                return Ok(());
            }
            match save(&track) {
                Ok(Outcome::Saved(_)) => counts.saved += 1,
                Ok(Outcome::Exists(_)) => counts.existing += 1,
                Err(_) if control.is_cancelled() => return Ok(()),
                Err(_) => counts.failed += 1,
            }
            update(counts, expected);
        }
    }
    Ok(())
}

fn resolve_url(vk: &Vk, track: &Track) -> Result<reqwest::Url> {
    vk.audio_url(track)
        .map_err(|_| anyhow::anyhow!("VK не вернул ссылку для скачивания"))
}

fn save(
    track: &Track,
    name: &str,
    folder: &Path,
    ffmpeg: Option<&Path>,
    cancelled: &AtomicBool,
    resolve: impl FnOnce() -> Result<reqwest::Url>,
) -> Result<Outcome> {
    if !folder.is_dir() {
        bail!("Папка для скачивания недоступна");
    }
    let output = folder.join(name);
    if output.is_file() {
        return Ok(Outcome::Exists(output));
    }
    let mut command = Command::new(match ffmpeg {
        Some(path) => path.to_path_buf(),
        None => ffmpeg_path()?,
    });
    let url = resolve()?;
    if cancelled.load(Ordering::Relaxed) {
        bail!("Скачивание отменено");
    }
    let temporary = TemporaryFile(folder.join(format!(".snailx-{}.part", uuid::Uuid::new_v4())));
    command.args([
        "-protocol_whitelist",
        "https,tls,tcp,crypto",
        "-rw_timeout",
        "15000000",
        "-tls_verify",
        "1",
        "-i",
        url.as_str(),
    ]);
    convert(&mut command, track, &temporary.0, cancelled)?;

    let source_name = wide(&temporary.0);
    let target_name = wide(&output);
    let moved = unsafe { MoveFileW(PCWSTR(source_name.as_ptr()), PCWSTR(target_name.as_ptr())) };
    if let Err(error) = moved {
        if output.is_file() {
            return Ok(Outcome::Exists(output));
        }
        return Err(error).context("Не удалось сохранить MP3 в выбранную папку");
    }
    Ok(Outcome::Saved(output))
}

fn ffmpeg_path() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("ffmpeg.exe"))
        .chain(
            std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join("MusicMMKZ").join("FFmpeg").join("ffmpeg.exe")),
        )
        .find(|path| path.is_file())
        .context("Не найден FFmpeg. Добавьте ffmpeg.exe в PATH")
}

fn convert(
    command: &mut Command,
    track: &Track,
    output: &Path,
    cancelled: &AtomicBool,
) -> Result<()> {
    let job = DownloadJob::new().context("Не удалось подготовить скачивание")?;
    if let Some(album) = track
        .album
        .as_ref()
        .and_then(|album| album.title.as_deref())
    {
        command.args(["-metadata", &format!("album={album}")]);
    }
    let mut child = command
        .args([
            "-nostdin",
            "-n",
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-c:a",
            "libmp3lame",
        ])
        .args([
            "-q:a",
            "2",
            "-threads",
            "1",
            "-id3v2_version",
            "3",
            "-f",
            "mp3",
        ])
        .args(["-metadata", &format!("artist={}", track.artist)])
        .args(["-metadata", &format!("title={}", track.title)])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Не удалось запустить FFmpeg")?;
    let attached = unsafe { AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle())) };
    if let Err(error) = attached {
        if child.try_wait()?.is_some_and(|status| status.success()) {
            return check_output(output);
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(error).context("Не удалось запустить скачивание в фоне");
    }
    loop {
        if let Some(status) = child
            .try_wait()
            .context("Не удалось дождаться завершения FFmpeg")?
        {
            if !status.success() {
                bail!("FFmpeg не смог скачать или преобразовать трек");
            }
            return check_output(output);
        }
        if cancelled.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Скачивание отменено");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn check_output(path: &Path) -> Result<()> {
    if fs::metadata(path).context("MP3 не был создан")?.len() == 0 {
        bail!("FFmpeg вернул пустой файл");
    }
    Ok(())
}

struct DownloadJob(HANDLE);

impl DownloadJob {
    fn new() -> windows::core::Result<Self> {
        let job = Self(unsafe { CreateJobObjectW(None, PCWSTR::null()) }?);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
        }
        Ok(job)
    }
}

impl Drop for DownloadJob {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn file_name(track: &Track) -> String {
    let name = safe_name(
        &format!("{} - {}", track.artist, track.title),
        &track.full_id(),
    );
    format!("{name}.mp3")
}

fn batch_track_name(used: &mut HashMap<String, (i64, i64)>, track: &Track) -> String {
    let original = file_name(track);
    let key = (track.owner_id, track.id);
    let mut name = original.clone();
    let mut suffix = 1;
    while *used.entry(name.to_lowercase()).or_insert(key) != key {
        let stem = original.strip_suffix(".mp3").unwrap_or(&original);
        name = if suffix == 1 {
            format!("{stem} [{}].mp3", track.full_id())
        } else {
            format!("{stem} [{}-{suffix}].mp3", track.full_id())
        };
        suffix += 1;
    }
    name
}

fn safe_name(label: &str, fallback: &str) -> String {
    let mut name = String::new();
    let mut units = 0;
    for character in label.chars() {
        if character.is_control() || "<>:\"/\\|?*".contains(character) {
            continue;
        }
        units += character.len_utf16();
        if units > 160 {
            break;
        }
        name.push(character);
    }
    let name = name.trim_matches([' ', '.']);
    if name.is_empty() || name == "-" {
        return fallback.into();
    }
    let first = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let serial = (first.starts_with("COM") || first.starts_with("LPT"))
        && first.get(3..).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    let prefix = if matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL") || serial {
        "_"
    } else {
        ""
    };
    format!("{prefix}{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_keeps_track_metadata_inside_the_selected_folder() {
        let track = Track {
            artist: "../CON.".into(),
            title: "Трек: \"живой\"".into(),
            ..Track::default()
        };
        assert_eq!(file_name(&track), "_CON. - Трек живой.mp3");
        let long = Track {
            artist: "🎵".repeat(200),
            ..Track::default()
        };
        assert!(file_name(&long).encode_utf16().count() <= 164);
        assert_eq!(safe_name("..", "Плейлист"), "Плейлист");
    }

    #[test]
    fn playlist_download_walks_pages_and_keeps_going_after_a_track_fails() -> Result<()> {
        let control = Control::default();
        let mut counts = BatchCounts::default();
        let mut offsets = Vec::new();
        let mut updates = Vec::new();
        save_pages(
            &control,
            &mut counts,
            |offset| {
                offsets.push(offset);
                let ids = if offset == 0 { vec![1, 2] } else { vec![3, 4] };
                Ok(Page {
                    count: 4,
                    items: ids
                        .into_iter()
                        .map(|id| Track {
                            id,
                            ..Track::default()
                        })
                        .collect(),
                })
            },
            |track| match track.id {
                2 => bail!("fixture failure"),
                3 => Ok(Outcome::Exists(PathBuf::new())),
                _ => Ok(Outcome::Saved(PathBuf::new())),
            },
            |counts, total| updates.push((counts.processed(), total)),
        )?;
        assert_eq!(offsets, vec![0, 2]);
        assert_eq!((counts.saved, counts.existing, counts.failed), (2, 1, 1));
        assert_eq!(updates.last(), Some(&(4, 4)));
        Ok(())
    }

    #[test]
    fn pause_blocks_the_next_track_and_cancelling_releases_it() {
        use std::sync::mpsc;

        let control = Control::default();
        assert!(control.toggle_pause());
        std::thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let worker = &control;
            scope.spawn(move || send.send(worker.wait_until_ready()).unwrap());
            let while_paused = receive.recv_timeout(Duration::from_millis(40));
            control.cancel();
            assert_eq!(while_paused, Err(mpsc::RecvTimeoutError::Timeout));
            assert!(!receive.recv_timeout(Duration::from_secs(2)).unwrap());
        });
    }

    #[test]
    fn playlist_cancel_keeps_completed_tracks_and_stops_before_the_next_track() -> Result<()> {
        let control = Control::default();
        let mut counts = BatchCounts::default();
        save_pages(
            &control,
            &mut counts,
            |offset| {
                assert_eq!(offset, 0);
                Ok(Page {
                    count: 20,
                    items: vec![Track::default(); 2],
                })
            },
            |_| {
                assert!(!control.is_cancelled());
                control.cancel();
                Ok(Outcome::Saved(PathBuf::new()))
            },
            |_, _| {},
        )?;
        assert_eq!((counts.saved, counts.failed), (1, 0));
        Ok(())
    }

    #[test]
    fn different_tracks_with_the_same_title_get_separate_playlist_files() {
        let mut names = HashMap::new();
        let mut track = Track {
            owner_id: 7,
            id: 1,
            artist: "Snail X".into(),
            title: "Live".into(),
            ..Track::default()
        };
        assert_eq!(batch_track_name(&mut names, &track), "Snail X - Live.mp3");
        track.id = 2;
        track.title = "live".into();
        let expected = "Snail X - live [7_2].mp3";
        assert_eq!(batch_track_name(&mut names, &track), expected);
        assert_eq!(batch_track_name(&mut names, &track), expected);
    }

    #[test]
    #[ignore = "requires the FFmpeg executable in PATH"]
    fn converts_local_hls_to_tagged_mp3() -> Result<()> {
        let ffmpeg = ffmpeg_path()?;
        let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("download-test");
        fs::create_dir_all(&folder)?;
        let playlist = TemporaryFile(folder.join(format!("{}.m3u8", uuid::Uuid::new_v4())));
        let segment = TemporaryFile(playlist.0.with_extension("ts"));
        let output = TemporaryFile(playlist.0.with_extension("mp3"));
        let status = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-c:a",
                "aac",
            ])
            .arg(&segment.0)
            .status()?;
        assert!(status.success());
        fs::write(&playlist.0, format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\n{}\n#EXT-X-ENDLIST\n",
            segment.0.file_name().unwrap().to_string_lossy()
        ))?;

        let track = Track {
            artist: "Snail X".into(),
            title: "Тест".into(),
            ..Track::default()
        };
        let mut command = Command::new(&ffmpeg);
        command
            .args(["-protocol_whitelist", "file,crypto", "-i"])
            .arg(&playlist.0);
        convert(&mut command, &track, &output.0, &AtomicBool::new(false))?;
        let mp3 = fs::read(&output.0)?;
        assert!(mp3.starts_with(b"ID3"));
        assert!(mp3
            .windows(b"Snail X".len())
            .any(|bytes| bytes == b"Snail X"));

        let cancelled = AtomicBool::new(false);
        let interrupted_path = playlist.0.with_extension("part");
        let interrupted = TemporaryFile(interrupted_path.clone());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(250));
                cancelled.store(true, Ordering::Relaxed);
            });
            let mut command = Command::new(ffmpeg);
            command
                .args(["-re", "-stream_loop", "-1", "-i"])
                .arg(&segment.0)
                .args(["-t", "8"]);
            let result = convert(&mut command, &track, &interrupted.0, &cancelled);
            assert!(matches!(result, Err(error) if error.to_string() == "Скачивание отменено"));
        });
        drop(interrupted);
        assert!(!interrupted_path.exists());
        Ok(())
    }
}
