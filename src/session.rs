use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::prelude::{Engine, BASE64_STANDARD};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

fn app_dir() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Папка LocalAppData недоступна")?)
            .join("MusicM")
            .join("Rust"),
    )
}

fn session_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("session.dat"))
}

fn playback_mode_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("playback_mode.txt"))
}

fn web_session_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("web_session.dat"))
}

/// Отдельная энтропия для cookies веб-сессии, как у токена с `MusicM.Token.v1`.
const WEB_ENTROPY: [u8; 18] = *b"MusicM.Rust.Web.v1";
const ACCOUNT_ENTROPY: &[u8; 22] = b"MusicM.Rust.Accounts.1";

#[derive(Default, Deserialize, Serialize)]
struct Accounts {
    active: Option<i64>,
    profiles: Vec<StoredAccount>,
}

impl Accounts {
    fn update(&mut self, id: i64, session: SavedSession, name: Option<&str>) -> bool {
        if let Some(name) = name {
            self.profiles.retain(|account| account.id != id);
            self.profiles.insert(
                0,
                StoredAccount {
                    id,
                    name: name.to_owned(),
                    session,
                },
            );
            self.active = Some(id);
        } else if let Some(account) = self.profiles.iter_mut().find(|account| account.id == id) {
            account.session = session;
        } else {
            return false;
        }
        true
    }

    fn remove(&mut self, id: i64) {
        self.profiles.retain(|account| account.id != id);
        if self.active == Some(id) {
            self.active = None;
        }
    }
}

#[derive(Deserialize, Serialize)]
struct StoredAccount {
    id: i64,
    name: String,
    session: SavedSession,
}

pub struct AccountInfo {
    pub id: i64,
    pub name: String,
}

#[derive(Deserialize, Serialize)]
pub struct SavedSession {
    pub token: String,
    pub user_id: Option<i64>,
    pub web_session: Option<String>,
}

impl SavedSession {
    pub fn new(token: String, web_session: Option<String>) -> Self {
        Self {
            token,
            user_id: None,
            web_session,
        }
    }

    fn decode(contents: String) -> Result<Self> {
        if contents.starts_with('{') {
            serde_json::from_str(&contents).context("Не удалось прочитать сохранённую сессию")
        } else {
            Ok(Self::new(contents, None))
        }
    }
}

pub fn has_saved_session() -> bool {
    match read_accounts() {
        Ok(Some(accounts)) => accounts.active.is_some(),
        Ok(None) => session_path().is_ok_and(|path| path.is_file()),
        Err(_) => true,
    }
}

pub fn restore() -> Result<SavedSession> {
    if let Some(accounts) = read_accounts()? {
        let id = accounts.active.context("Выберите сохранённый аккаунт")?;
        return account_session(accounts, id);
    }
    let path = session_path()?;
    let mut encrypted = fs::read(path).context("Не удалось прочитать сохранённый вход")?;
    let contents = decrypt(&mut encrypted, *b"MusicM.Rust.Session.v1")
        .context("Не удалось раскрыть сохранённый вход")?;
    let mut session = SavedSession::decode(contents)?;
    if session.user_id.is_none() && session.web_session.is_none() {
        session.web_session = restore_legacy_web_session();
    }
    Ok(session)
}

fn accounts_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("accounts.dat"))
}

fn lock_accounts() -> Result<File> {
    let directory = app_dir()?;
    fs::create_dir_all(&directory)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("accounts.lock"))?;
    lock.lock().context("Список аккаунтов недоступен")?;
    Ok(lock)
}

fn read_accounts() -> Result<Option<Accounts>> {
    read_accounts_at(&accounts_path()?)
}

fn read_accounts_at(path: &Path) -> Result<Option<Accounts>> {
    let mut encrypted = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Не удалось прочитать список аккаунтов"),
    };
    let contents = decrypt(&mut encrypted, *ACCOUNT_ENTROPY)
        .context("Не удалось открыть сохранённые аккаунты")?;
    Ok(Some(
        serde_json::from_str(&contents).context("Не удалось прочитать список аккаунтов")?,
    ))
}

fn write_accounts(path: &Path, accounts: &Accounts) -> Result<()> {
    let mut plain = serde_json::to_vec(accounts)?;
    let result = encrypt(&mut plain, *ACCOUNT_ENTROPY);
    plain.fill(0);
    let encrypted = result?;
    let parent = path.parent().context("Не определена папка сессии")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".accounts-{}.tmp", uuid::Uuid::new_v4()));
    let result = fs::write(&temporary, encrypted).and_then(|_| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    Ok(result?)
}

fn account_session(accounts: Accounts, id: i64) -> Result<SavedSession> {
    accounts
        .profiles
        .into_iter()
        .find(|account| account.id == id)
        .map(|account| account.session)
        .context("Сохранённый аккаунт больше недоступен")
}

pub fn list_accounts() -> Result<Vec<AccountInfo>> {
    Ok(read_accounts()?
        .unwrap_or_default()
        .profiles
        .into_iter()
        .map(|account| AccountInfo {
            id: account.id,
            name: account.name,
        })
        .collect())
}

pub fn restore_account(id: i64) -> Result<SavedSession> {
    account_session(read_accounts()?.unwrap_or_default(), id)
}

pub fn save(session: SavedSession, name: Option<&str>) -> Result<()> {
    let id = session.user_id.context("Нет подтверждённого аккаунта")?;
    let _guard = lock_accounts()?;
    let mut accounts = read_accounts()?.unwrap_or_default();
    if !accounts.update(id, session, name) {
        return Ok(());
    }
    write_accounts(&accounts_path()?, &accounts)?;
    let _ = remove_if_exists(session_path()?);
    let _ = remove_if_exists(web_session_path()?);
    Ok(())
}

pub fn forget_account(id: i64) -> Result<()> {
    let _guard = lock_accounts()?;
    let mut accounts = read_accounts()?.unwrap_or_default();
    accounts.remove(id);
    write_accounts(&accounts_path()?, &accounts)?;
    remove_if_exists(session_path()?)?;
    remove_if_exists(web_session_path()?)
}

fn restore_legacy_web_session() -> Option<String> {
    let path = web_session_path().ok()?;
    let mut encrypted = fs::read(path).ok()?;
    decrypt(&mut encrypted, WEB_ENTROPY).ok()
}

fn remove_if_exists(path: PathBuf) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

pub fn save_playback_mode(mode: &str) -> Result<()> {
    save_setting(playback_mode_path()?, mode)
}

#[derive(Default)]
pub struct LibraryMarks {
    copies: HashMap<(i64, i64), i64>,
    deleted: HashSet<i64>,
}

#[derive(Deserialize, Serialize)]
struct StoredLibraryMarks {
    copies: Vec<(i64, i64, i64)>,
    deleted: HashSet<i64>,
}

impl LibraryMarks {
    pub fn restore(account: i64) -> Self {
        let result = app_dir().ok().and_then(|dir| {
            let data = fs::read(dir.join(format!("library-marks-{account}.json"))).ok()?;
            serde_json::from_slice::<StoredLibraryMarks>(&data).ok()
        });
        result.map_or_else(Self::default, |stored| Self {
            copies: stored
                .copies
                .into_iter()
                .map(|(owner, source, copy)| ((owner, source), copy))
                .collect(),
            deleted: stored.deleted,
        })
    }

    pub fn save(&self, account: i64) -> Result<()> {
        let marks = StoredLibraryMarks {
            copies: self
                .copies
                .iter()
                .map(|(&(owner, source), &copy)| (owner, source, copy))
                .collect(),
            deleted: self.deleted.clone(),
        };
        save_setting(
            app_dir()?.join(format!("library-marks-{account}.json")),
            &serde_json::to_string(&marks)?,
        )
    }

    pub fn saved_id(&self, account: i64, source: (i64, i64)) -> Option<i64> {
        let id = if source.0 == account {
            source.1
        } else {
            *self.copies.get(&source)?
        };
        (!self.deleted.contains(&id)).then_some(id)
    }

    pub fn mark_saved(&mut self, account: i64, source: (i64, i64), copy: i64) {
        if source.0 != account {
            self.copies.insert(source, copy);
        }
        self.deleted.remove(&copy);
    }

    pub fn mark_deleted(&mut self, id: i64) {
        self.deleted.insert(id);
    }
}

pub fn save_broadcast(account_id: i64, enabled: bool) -> Result<()> {
    save_setting(
        app_dir()?.join(format!("broadcast-{account_id}.txt")),
        if enabled { "1" } else { "0" },
    )
}

pub fn restore_broadcast(account_id: i64) -> bool {
    app_dir()
        .and_then(|dir| {
            Ok(fs::read_to_string(
                dir.join(format!("broadcast-{account_id}.txt")),
            )?)
        })
        .is_ok_and(|value| value.trim() == "1")
}

pub fn restore_close_to_tray() -> Option<bool> {
    match fs::read_to_string(app_dir().ok()?.join("close_to_tray.txt"))
        .ok()?
        .trim()
    {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

pub fn save_close_to_tray(enabled: bool) -> Result<()> {
    save_setting(
        app_dir()?.join("close_to_tray.txt"),
        if enabled { "1" } else { "0" },
    )
}

pub fn restore_lyrics_source() -> Option<i32> {
    let saved = fs::read_to_string(app_dir().ok()?.join("lyrics_source.txt")).ok()?;
    saved
        .trim()
        .parse()
        .ok()
        .filter(|source| (0..=3).contains(source))
}

pub fn save_lyrics_source(source: i32) -> Result<()> {
    save_setting(app_dir()?.join("lyrics_source.txt"), &source.to_string())
}

pub fn restore_align_lyrics() -> bool {
    app_dir()
        .ok()
        .and_then(|dir| fs::read_to_string(dir.join("align_lyrics.txt")).ok())
        .is_some_and(|value| value.trim() == "1")
}

pub fn save_align_lyrics(enabled: bool) -> Result<()> {
    save_setting(
        app_dir()?.join("align_lyrics.txt"),
        if enabled { "1" } else { "0" },
    )
}

/// Экспериментальная раскладка текста без таймингов. По умолчанию выключена.
pub fn restore_align_generate() -> bool {
    app_dir()
        .ok()
        .and_then(|dir| fs::read_to_string(dir.join("align_generate.txt")).ok())
        .is_some_and(|value| value.trim() == "1")
}

pub fn save_align_generate(enabled: bool) -> Result<()> {
    save_setting(
        app_dir()?.join("align_generate.txt"),
        if enabled { "1" } else { "0" },
    )
}

pub fn restore_download_folder() -> Option<PathBuf> {
    let path = app_dir().ok()?.join("download_folder.json");
    let folder: PathBuf = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    folder.is_absolute().then_some(folder)
}

pub fn restore_skipped_performers() -> HashSet<String> {
    if let Some(saved) = app_dir()
        .ok()
        .and_then(|dir| fs::read(dir.join("skipped_performers.json")).ok())
    {
        return serde_json::from_slice(&saved).unwrap_or_default();
    }
    let Ok(database) = legacy_database() else {
        return HashSet::new();
    };
    let Ok(mut query) = database.prepare("SELECT Performer FROM SkipPerfmormer") else {
        return HashSet::new();
    };
    let Ok(rows) = query.query_map([], |row| row.get::<_, String>(0)) else {
        return HashSet::new();
    };
    rows.filter_map(Result::ok)
        .filter(|name| !name.is_empty())
        .collect()
}

pub fn save_skipped_performers(performers: &HashSet<String>) -> Result<()> {
    save_setting(
        app_dir()?.join("skipped_performers.json"),
        &serde_json::to_string(performers)?,
    )
}

pub fn save_download_folder(folder: &std::path::Path) -> Result<()> {
    save_setting(
        app_dir()?.join("download_folder.json"),
        &serde_json::to_string(folder)?,
    )
}

pub fn load_alignment(id: &str) -> Option<crate::align::Analysis> {
    let path = app_dir().ok()?.join("align").join(format!("{id}.json"));
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn save_alignment(id: &str, analysis: &crate::align::Analysis) -> Result<()> {
    let path = app_dir()?.join("align").join(format!("{id}.json"));
    save_setting(path, &serde_json::to_string(analysis)?)
}

fn save_setting(path: PathBuf, value: &str) -> Result<()> {
    let parent = path.parent().context("Не определена папка настроек")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".setting-{}.tmp", uuid::Uuid::new_v4()));
    let result =
        fs::write(&temporary, value.as_bytes()).and_then(|_| fs::rename(&temporary, &path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(result?)
}

pub fn restore_playback_mode() -> Option<String> {
    let path = playback_mode_path().ok()?;
    let value = fs::read_to_string(path).ok()?;
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn legacy_database() -> Result<Connection> {
    let appdata = std::env::var_os("APPDATA").context("Папка AppData недоступна")?;
    let path = PathBuf::from(appdata)
        .join("MusicMMKZ")
        .join("dbqkorozydatabase.db");
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("Файл для импорта входа недоступен")
}

pub fn legacy_device_id(account_id: i64) -> Option<String> {
    let stored: Option<String> = legacy_database()
        .ok()?
        .query_row(
            "SELECT DeviceId FROM Accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )
        .ok()?;
    unprotect(&stored?).ok().filter(|id| !id.trim().is_empty())
}

/// Забирает снимок веб-сессии, сохранённый C#-версией для этого аккаунта.
pub fn import_legacy_web_session(account_id: i64) -> Option<String> {
    let stored: Option<String> = legacy_database()
        .ok()?
        .query_row(
            "SELECT WebSessionStored FROM Accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )
        .ok()?;
    let snapshot = unprotect(&stored?).ok()?;
    crate::web::from_legacy(&snapshot)
}

pub fn import_legacy() -> Result<String> {
    let database = legacy_database()?;
    let mut statement = database.prepare(
        "SELECT Token FROM Accounts WHERE Token IS NOT NULL AND Token <> '' ORDER BY Active DESC, rowid DESC",
    )?;
    let tokens = statement.query_map([], |row| row.get::<_, String>(0))?;
    for token in tokens {
        if let Ok(token) = unprotect(&token?) {
            if !token.trim().is_empty() {
                return Ok(token);
            }
        }
    }
    anyhow::bail!("В файле для импорта нет сохранённого входа")
}

fn unprotect(stored: &str) -> Result<String> {
    let Some(encoded) = stored.strip_prefix("dpapi:") else {
        return Ok(stored.to_owned());
    };
    let mut encrypted = BASE64_STANDARD.decode(encoded)?;
    decrypt(&mut encrypted, *b"MusicM.Token.v1")
}

fn decrypt(encrypted: &mut [u8], mut entropy: impl AsMut<[u8]>) -> Result<String> {
    let input = blob(encrypted)?;
    let entropy = blob(entropy.as_mut())?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        let text = if output.cbData == 0 {
            Ok(String::new())
        } else {
            let bytes = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let result = std::str::from_utf8(bytes).map(str::to_owned);
            bytes.fill(0);
            result
        };
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(text?)
    }
}

fn encrypt(plain: &mut [u8], mut entropy: impl AsMut<[u8]>) -> Result<Vec<u8>> {
    let input = blob(plain)?;
    let entropy = blob(entropy.as_mut())?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        let encrypted = if output.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec()
        };
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(encrypted)
    }
}

fn blob(bytes: &mut [u8]) -> Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_mut_ptr(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn encrypted_accounts_keep_credentials_separate_and_remember_the_selection(
    ) -> anyhow::Result<()> {
        use super::{account_session, read_accounts_at, write_accounts, Accounts, SavedSession};
        use anyhow::Context;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test-accounts-{}.dat", uuid::Uuid::new_v4()));
        let fixture = |id, token: &str| SavedSession {
            user_id: Some(id),
            token: token.into(),
            web_session: Some(format!("fixture-cookies-{id}")),
        };
        let mut accounts = Accounts::default();
        assert!(accounts.update(11, fixture(11, "fixture-token-a"), Some("First")));
        assert!(accounts.update(22, fixture(22, "fixture-token-b"), Some("Second")));
        assert!(accounts.update(11, fixture(11, "fixture-refreshed-a"), None));
        write_accounts(&path, &accounts).context("create encrypted fixture")?;
        let encrypted = std::fs::read(&path)?;
        assert!(!encrypted
            .windows(b"fixture-token-b".len())
            .any(|bytes| bytes == b"fixture-token-b"));
        let mut accounts = read_accounts_at(&path)?.unwrap();
        assert_eq!(accounts.active, Some(22));
        accounts.remove(22);
        assert!(!accounts.update(22, fixture(22, "fixture-stale"), None));
        assert_eq!(accounts.active, None);
        write_accounts(&path, &accounts).context("replace encrypted fixture")?;
        let accounts = read_accounts_at(&path)?.unwrap();
        std::fs::remove_file(path).context("remove encrypted fixture")?;
        let restored = account_session(accounts, 11)?;
        assert_eq!(restored.token, "fixture-refreshed-a");
        assert_eq!(restored.web_session.as_deref(), Some("fixture-cookies-11"));
        Ok(())
    }

    #[test]
    fn saved_session_binds_cookies_to_the_verified_account() {
        let session = super::SavedSession {
            token: "fixture-token".into(),
            user_id: Some(42),
            web_session: Some("fixture-cookies".into()),
        };
        let mut plain = serde_json::to_vec(&session).unwrap();
        let mut encrypted = super::encrypt(&mut plain, *b"MusicM.Rust.Session.v1").unwrap();
        let restored = super::SavedSession::decode(
            super::decrypt(&mut encrypted, *b"MusicM.Rust.Session.v1").unwrap(),
        )
        .unwrap();
        assert_eq!(restored.user_id, Some(42));
        assert_eq!(restored.web_session.as_deref(), Some("fixture-cookies"));
        let old = super::SavedSession::decode("legacy-token".into()).unwrap();
        assert_eq!(old.token, "legacy-token");
        assert_eq!(old.user_id, None);
    }

    #[test]
    fn library_marks_use_the_saved_copy_and_update_the_source_track() {
        let mut marks = super::LibraryMarks::default();
        assert_eq!(marks.saved_id(42, (-9, 55)), None);
        marks.mark_saved(42, (-9, 55), 99);
        assert_eq!(marks.saved_id(42, (-9, 55)), Some(99));
        assert_eq!(marks.saved_id(42, (42, 99)), Some(99));
        marks.mark_deleted(99);
        assert_eq!(marks.saved_id(42, (-9, 55)), None);
        assert_eq!(marks.saved_id(42, (42, 99)), None);
        marks.mark_saved(42, (42, 99), 99);
        assert_eq!(marks.saved_id(42, (-9, 55)), Some(99));
    }

    #[test]
    fn dpapi_round_trip_uses_distinct_entropy() {
        let mut plain = *b"local test session";
        let mut data = super::encrypt(&mut plain, *b"MusicM.Rust.Session.v1").unwrap();
        assert_ne!(data, plain);
        assert!(super::decrypt(&mut data, *b"MusicM.Token.v1").is_err());
        assert_eq!(
            super::decrypt(&mut data, *b"MusicM.Rust.Session.v1").unwrap(),
            "local test session"
        );
    }

    #[test]
    fn web_session_round_trip_uses_its_own_entropy() {
        let mut plain = *b"[{\"name\":\"remixsid\"}]";
        let mut data = super::encrypt(&mut plain, super::WEB_ENTROPY).unwrap();
        assert_ne!(data, plain);
        assert!(super::decrypt(&mut data, *b"MusicM.Rust.Session.v1").is_err());
        assert_eq!(
            super::decrypt(&mut data, super::WEB_ENTROPY).unwrap(),
            "[{\"name\":\"remixsid\"}]"
        );
    }
}
