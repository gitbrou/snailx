//! Веб-сессия VK: cookies, полученные при QR-входе, и продление токена
//! через `web_token`, как в `WebSessionTokenRefreshHandler.cs` из C#-версии.

use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use reqwest::blocking::{Client, Response};
use reqwest::header::{COOKIE, ORIGIN, REFERER};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const LOGIN_URL: &str = "https://login.vk.ru/";
const ORIGIN_URL: &str = "https://id.vk.ru";
const MUSIC_ID: &str = "6287487";
const SESSION_DOMAINS: [&str; 2] = ["vk.ru", "login.vk.ru"];

/// Cookie веб-сессии в том же объёме, который C# хранит в `WebSessionStored`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default = "root_path")]
    pub path: String,
    #[serde(default)]
    pub expires: Option<i64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
}

fn root_path() -> String {
    "/".to_owned()
}

/// Забирает cookies из ответа VK и добавляет их к снимку сессии.
pub fn capture(into: &mut Vec<Cookie>, response: &Response) {
    let host = response
        .url()
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let set: Vec<(Cookie, bool)> = response
        .cookies()
        .map(|cookie| {
            let domain = cookie
                .domain()
                .map(|domain| domain.trim_start_matches('.').to_ascii_lowercase())
                .unwrap_or_else(|| host.clone());
            let removed = cookie.value().is_empty() || cookie.max_age() == Some(Duration::ZERO);
            let expires = cookie
                .expires()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|time| time.as_secs() as i64);
            (
                Cookie {
                    name: cookie.name().to_owned(),
                    value: cookie.value().to_owned(),
                    domain,
                    path: cookie.path().unwrap_or("/").to_owned(),
                    expires,
                    secure: cookie.secure(),
                    http_only: cookie.http_only(),
                },
                removed,
            )
        })
        .collect();
    for (cookie, removed) in set {
        if removed {
            into.retain(|existing| {
                !(existing.name == cookie.name && existing.domain == cookie.domain)
            });
        } else {
            merge(into, cookie);
        }
    }
}

pub fn merge(into: &mut Vec<Cookie>, cookie: Cookie) {
    if let Some(existing) = into
        .iter_mut()
        .find(|existing| existing.name == cookie.name && existing.domain == cookie.domain)
    {
        *existing = cookie;
    } else {
        into.push(cookie);
    }
}

pub fn export(cookies: &[Cookie]) -> String {
    // C# хранит только cookies доменов vk.ru и login.vk.ru.
    let session: Vec<&Cookie> = cookies
        .iter()
        .filter(|cookie| {
            SESSION_DOMAINS.contains(
                &cookie
                    .domain
                    .trim_start_matches('.')
                    .to_ascii_lowercase()
                    .as_str(),
            )
        })
        .collect();
    serde_json::to_string(&session).unwrap_or_else(|_| "[]".to_owned())
}

pub fn restore(snapshot: &str) -> Vec<Cookie> {
    serde_json::from_str(snapshot).unwrap_or_default()
}

fn domain_matches(domain: &str, host: &str) -> bool {
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
}

fn cookie_header(cookies: &[Cookie], host: &str) -> Option<String> {
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|cookie| domain_matches(&cookie.domain, host))
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

pub struct Refreshed {
    pub token: String,
    pub snapshot: String,
}

/// Повторяет `WebQrSession.RefreshAsync`: `web_token` по сохранённым cookies.
pub fn refresh(client: &Client, snapshot: &str, expected_user: Option<i64>) -> Result<Refreshed> {
    let mut cookies = restore(snapshot);
    let mut request = client
        .post(format!("{LOGIN_URL}?act=web_token"))
        .header(ORIGIN, ORIGIN_URL)
        .header(REFERER, ORIGIN_URL)
        .form(&[("version", "1"), ("app_id", MUSIC_ID)]);
    if let Some(header) = cookie_header(&cookies, "login.vk.ru") {
        request = request.header(COOKIE, header);
    }
    let response = request
        .send()
        .and_then(Response::error_for_status)
        .context("VK не продлил сессию")?;
    capture(&mut cookies, &response);
    let body = response.text().context("Не удалось прочитать ответ VK")?;
    let parsed = first_json(&body).context("Некорректный ответ VK")?;
    let data = parsed
        .get("data")
        .filter(|data| data.is_object())
        .context("VK не продлил сессию")?;
    let token = required(data, "access_token")?.to_owned();
    let user_id = data.get("user_id").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    });
    ensure_same_account(expected_user, user_id)?;
    Ok(Refreshed {
        token,
        snapshot: export(&cookies),
    })
}

pub(crate) fn ensure_same_account(expected: Option<i64>, actual: Option<i64>) -> Result<()> {
    if let (Some(expected), Some(actual)) = (expected, actual) {
        if expected != actual {
            bail!("VK не подтвердил тот же аккаунт");
        }
    }
    Ok(())
}

/// Переводит снимок `WebSessionStored` из базы C# в формат Rust.
pub fn from_legacy(snapshot: &str) -> Option<String> {
    let items = serde_json::from_str::<Vec<Value>>(snapshot).ok()?;
    let cookies: Vec<Cookie> = items
        .iter()
        .filter_map(|item| {
            let name = item.get("Name").and_then(Value::as_str)?;
            let value = item.get("Value").and_then(Value::as_str)?;
            if value.is_empty() {
                return None;
            }
            let domain = item
                .get("Domain")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_start_matches('.')
                .to_ascii_lowercase();
            if !SESSION_DOMAINS.contains(&domain.as_str()) {
                return None;
            }
            Some(Cookie {
                name: name.to_owned(),
                value: value.to_owned(),
                domain,
                path: item
                    .get("Path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_owned(),
                expires: None,
                secure: item.get("Secure").and_then(Value::as_bool).unwrap_or(false),
                http_only: item
                    .get("HttpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect();
    (!cookies.is_empty()).then(|| export(&cookies))
}

pub(crate) fn first_json(input: &str) -> Result<Value> {
    let input = input.trim_start();
    let value = Value::deserialize(&mut serde_json::Deserializer::from_str(
        input.strip_prefix("<!--").unwrap_or(input),
    ))?;
    anyhow::ensure!(value.is_object(), "ожидался объект JSON");
    Ok(value)
}

fn required<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|part| !part.is_empty())
        .with_context(|| format!("VK не вернул поле {field}"))
}

#[cfg(test)]
mod tests {
    use super::{cookie_header, ensure_same_account, export, from_legacy, restore, Cookie};

    fn cookie(name: &str, domain: &str) -> Cookie {
        Cookie {
            name: name.to_owned(),
            value: "value".into(),
            domain: domain.to_owned(),
            path: "/".into(),
            expires: None,
            secure: true,
            http_only: true,
        }
    }

    #[test]
    fn cookies_round_trip_and_filter_by_domain() {
        let cookies = vec![cookie("remixsid", "vk.ru"), cookie("p", "login.vk.ru")];
        let snapshot = export(&cookies);
        assert_eq!(restore(&snapshot), cookies);
        let header = cookie_header(&cookies, "login.vk.ru").unwrap();
        assert!(header.contains("remixsid=value"));
        assert!(header.contains("p=value"));
        let api = cookie_header(&cookies, "api.vk.ru").unwrap();
        assert!(api.contains("remixsid=value"));
        assert!(!api.contains("p=value"));
        assert!(cookie_header(&cookies, "notvk.ru").is_none());
    }

    #[test]
    fn maps_the_csharp_web_session_snapshot() {
        let legacy = r#"[
            {"Name":"remixsid","Value":"abc","Domain":".vk.ru","Path":"/",
             "Expires":"2026-12-31T00:00:00","Secure":true,"HttpOnly":true},
            {"Name":"other","Value":"x","Domain":".example.com","Path":"/"}
        ]"#;
        let snapshot = from_legacy(legacy).unwrap();
        let cookies = restore(&snapshot);
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "remixsid");
        assert_eq!(cookies[0].domain, "vk.ru");
        assert!(cookies[0].secure && cookies[0].http_only);
        assert!(from_legacy("[]").is_none());
    }

    #[test]
    fn refresh_requires_the_same_account() {
        assert!(ensure_same_account(Some(12), Some(34)).is_err());
        ensure_same_account(Some(12), Some(12)).unwrap();
        ensure_same_account(Some(12), None).unwrap();
        ensure_same_account(None, Some(34)).unwrap();
    }
}
