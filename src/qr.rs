use std::cell::RefCell;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::prelude::{Engine, BASE64_STANDARD};
use reqwest::blocking::Client;
use reqwest::header::{ORIGIN, REFERER};
use reqwest::{redirect, Url};
use serde_json::Value;

use crate::web;

const SITE_ID: &str = "7913379";
const MUSIC_ID: &str = "6287487";
const ORIGIN_URL: &str = "https://id.vk.ru";
const RETURN_URL: &str = "https://vk.ru/";
const VK_LOGIN: &str = "https://login.vk.ru/";
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub enum Event {
    Code {
        width: u32,
        rgb: Vec<u8>,
    },
    Status {
        text: &'static str,
        needs_code: bool,
    },
}

/// Результат входа по QR: токен и cookies, которыми его можно продлить.
pub struct Login {
    pub token: String,
    pub web_session: String,
}

struct Session {
    client: Client,
    anonymous: String,
    hash: String,
    uuid: String,
    init: Value,
    cookies: RefCell<Vec<web::Cookie>>,
}

pub fn run(codes: Receiver<String>, report: impl Fn(Event)) -> Result<Option<Login>> {
    let (session, url, expires) = Session::start()?;
    let qr = qrcode::QrCode::new(url.as_bytes()).context("Не удалось создать QR-код")?;
    let width = qr.width();
    let border = 4;
    let scale = (240 / (width + 2 * border)).max(1);
    let image_width = (width + 2 * border) * scale;
    let mut rgb = vec![255; image_width * image_width * 3];
    for y in 0..width {
        for x in 0..width {
            if qr[(x, y)] == qrcode::Color::Dark {
                for row in 0..scale {
                    let start =
                        (((y + border) * scale + row) * image_width + (x + border) * scale) * 3;
                    rgb[start..start + scale * 3].fill(0);
                }
            }
        }
    }
    report(Event::Code {
        width: image_width as u32,
        rgb,
    });
    report(Event::Status {
        text: "Отсканируйте QR-код",
        needs_code: false,
    });
    let deadline = Instant::now() + Duration::from_secs(expires.clamp(1, 600));
    let mut previous_status = None;
    while Instant::now() < deadline {
        match codes.recv_timeout(POLL_INTERVAL) {
            Ok(otp) => {
                let valid = session.validate(&otp)?;
                let (text, needs_code) = match valid {
                    0 => ("Код принят. Подтвердите вход на телефоне.", false),
                    1 => ("Неверный код. Попробуйте ещё раз.", true),
                    2 => bail!("Код подтверждения истёк. Обновите QR-код."),
                    _ => bail!("VK не принял код подтверждения"),
                };
                report(Event::Status { text, needs_code });
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {}
        }
        let status = session.check()?;
        let status_code = status
            .get("status")
            .and_then(Value::as_i64)
            .context("Неизвестный ответ VK")?;
        if previous_status == Some(status_code) {
            continue;
        }
        previous_status = Some(status_code);
        match status_code {
            0 | 200 => {}
            1 => report(Event::Status {
                text: "Подтвердите вход в приложении VK",
                needs_code: false,
            }),
            2 => return session.finish(&status).map(Some),
            3 => bail!("Вход отклонён в приложении VK"),
            4 => break,
            5 => report(Event::Status {
                text: "Введите код из приложения VK",
                needs_code: true,
            }),
            _ => bail!("VK вернул неизвестный статус входа"),
        }
    }
    bail!("QR-код истёк. Обновите его и попробуйте ещё раз.")
}

impl Session {
    fn start() -> Result<(Self, String, u64)> {
        let client = Client::builder()
            .cookie_store(true)
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 8 || !vk_web_host(attempt.url()) {
                    return attempt.error("VK redirect rejected");
                }
                attempt.follow()
            }))
            .referer(false)
            .timeout(Duration::from_secs(18))
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:143.0) Gecko/20100101 Firefox/143.0",
            )
            .build()?;
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        let html = client
            .get(format!("{ORIGIN_URL}/auth"))
            .query(&[
                ("app_id", SITE_ID),
                ("response_type", "silent_token"),
                ("redirect_uri", RETURN_URL),
                ("uuid", uuid.as_str()),
            ])
            .header(REFERER, RETURN_URL)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .context("Не удалось открыть страницу входа VK")?
            .text()?;
        let init = session_init(&html)?;
        if init
            .pointer("/auth/host_app_id")
            .map(Value::to_string)
            .as_deref()
            != Some(SITE_ID)
            && init.pointer("/auth/host_app_id").and_then(Value::as_str) != Some(SITE_ID)
        {
            bail!("VK вернул настройки другого приложения");
        }
        let uuid = init
            .pointer("/data/uuid")
            .and_then(Value::as_str)
            .map_or(uuid, str::to_owned);
        let mut session = Self {
            client,
            anonymous: String::new(),
            hash: String::new(),
            uuid,
            init,
            cookies: RefCell::new(Vec::new()),
        };
        session.anonymous = match session
            .init
            .pointer("/auth/anonymous_token")
            .and_then(Value::as_str)
        {
            Some(token) if !token.is_empty() => token.to_owned(),
            _ => required(
                &session.api("auth.getAnonymToken", "5.276", &[("client_id", SITE_ID)])?,
                "token",
            )?
            .to_owned(),
        };
        let data = session.api(
            "auth.getQrAuthData",
            "5.276",
            &[
                ("app_id", SITE_ID),
                ("origin", RETURN_URL.trim_end_matches('/')),
                ("lang", "0"),
            ],
        )?;
        let code = session.api(
            "auth.getAuthCode",
            "5.126",
            &[
                ("device_name", "Snail X"),
                ("auth_code_flow", "0"),
                (
                    "verification_hash",
                    required(&data, "code_auth_verification_hash")?,
                ),
                ("force_regenerate", "1"),
                ("anonymous_token", &session.anonymous),
            ],
        )?;
        let url = required(&code, "auth_url")?.to_owned();
        if !vk_web_host(&Url::parse(&url).context("VK вернул некорректную ссылку QR-кода")?)
        {
            bail!("Ссылка QR-кода ведёт за пределы VK");
        }
        session.hash = required(&code, "auth_hash")?.to_owned();
        let expires = code
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|&time| time > 0)
            .unwrap_or(120);
        Ok((session, url, expires))
    }

    fn check(&self) -> Result<Value> {
        self.api(
            "auth.checkAuthCode",
            "5.126",
            &[
                ("auth_hash", &self.hash),
                ("anonymous_token", &self.anonymous),
                ("web_auth", "1"),
            ],
        )
    }

    fn validate(&self, otp: &str) -> Result<i64> {
        self.api(
            "auth.validateAuthCode",
            "5.126",
            &[
                ("auth_hash", &self.hash),
                ("access_token", &self.anonymous),
                ("validation_code", otp),
            ],
        )?
        .get("status")
        .and_then(Value::as_i64)
        .context("VK не вернул результат проверки")
    }

    fn finish(&self, status: &Value) -> Result<Login> {
        if status.get("need_password").and_then(Value::as_bool) == Some(true) {
            bail!("VK требует дополнительное подтверждение паролем");
        }
        let encoded_return = BASE64_STANDARD.encode(RETURN_URL);
        let mut form = vec![
            ("token", required(status, "super_app_token")?),
            ("uuid", self.uuid.as_str()),
            ("app_id", SITE_ID),
            ("version", "1"),
            (
                "oauth_response_type",
                self.init
                    .pointer("/data/oauth/response_type")
                    .and_then(Value::as_str)
                    .unwrap_or("silent_token"),
            ),
            (
                "oauth_force_hash",
                flag(self.init.pointer("/data/oauth/force_hash")),
            ),
            (
                "is_oauth_migrated_flow",
                flag(self.init.pointer("/data/app/authorize_using_oauth_process")),
            ),
            ("is_registration", "0"),
            ("to", &encoded_return),
        ];
        if let Some(hash) = self
            .init
            .pointer("/data/oauth/hashes/vkid_oauth_hash")
            .and_then(Value::as_str)
        {
            form.push(("vkid_oauth_hash", hash));
        }
        let result = self.post(
            "Проверка QR-кода",
            &format!("{VK_LOGIN}?act=connect_code_auth"),
            &form,
        )?;
        let data = result
            .get("data")
            .filter(|data| data.is_object())
            .context("VK не открыл сессию")?;
        if result.get("type").and_then(Value::as_str) != Some("okay") {
            bail!("VK отклонил открытие сессии");
        }
        let callback = if let Some(url) = data
            .get("next_step_url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        {
            Some(Url::parse(url).context("Некорректный адрес подтверждения")?)
        } else if let Some(info) = data.get("auth_info").filter(|info| info.is_object()) {
            let mut url = Url::parse(RETURN_URL)?;
            url.query_pairs_mut()
                .append_pair("payload", &info.to_string());
            Some(url)
        } else {
            None
        };
        if let Some(callback) = callback {
            if !vk_web_host(&callback) {
                bail!("Подтверждение перенаправлено за пределы VK");
            }
            let response = self
                .client
                .get(callback)
                .header(REFERER, ORIGIN_URL)
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .map_err(|_| anyhow::anyhow!("VK не подтвердил веб-сессию"))?;
            web::capture(&mut self.cookies.borrow_mut(), &response);
        }
        let token = self.post(
            "Получение сессии",
            &format!("{VK_LOGIN}?act=web_token"),
            &[("version", "1"), ("app_id", MUSIC_ID)],
        )?;
        let data = token.get("data").unwrap_or(&Value::Null);
        Ok(Login {
            token: required(data, "access_token")?.to_owned(),
            web_session: web::export(&self.cookies.borrow()),
        })
    }

    fn api(&self, method: &str, version: &str, form: &[(&str, &str)]) -> Result<Value> {
        let url = format!("https://api.vk.ru/method/{method}?v={version}&client_id={SITE_ID}");
        self.post(method, &url, form)?
            .get("response")
            .cloned()
            .context("VK не вернул результат")
    }

    fn post(&self, stage: &str, url: &str, form: &[(&str, &str)]) -> Result<Value> {
        let response = self
            .client
            .post(url)
            .header(ORIGIN, ORIGIN_URL)
            .header(REFERER, ORIGIN_URL)
            .form(form)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|_| anyhow::anyhow!("{stage}: не удалось получить ответ VK"))?;
        web::capture(&mut self.cookies.borrow_mut(), &response);
        let body = response.text()?;
        let parsed =
            web::first_json(&body).with_context(|| format!("{stage}: некорректный ответ VK"))?;
        if let Some(error) = parsed.pointer("/error/error_code").and_then(Value::as_i64) {
            bail!("{stage}: ошибка VK {error}");
        }
        Ok(parsed)
    }
}

fn session_init(html: &str) -> Result<Value> {
    for (_, tail) in html
        .match_indices("window.init")
        .map(|(index, matched)| (index, &html[index + matched.len()..]))
    {
        if let Some(json) = tail.trim_start().strip_prefix('=') {
            if let Ok(value) = web::first_json(json) {
                return Ok(value);
            }
        }
    }
    bail!("Страница VK не содержит параметров входа")
}

fn required<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|part| !part.is_empty())
        .with_context(|| format!("VK не вернул поле {field}"))
}

fn flag(value: Option<&Value>) -> &'static str {
    match value {
        Some(Value::Bool(true)) => "1",
        Some(Value::Number(number)) if number.as_u64() == Some(1) => "1",
        Some(Value::String(text)) if matches!(text.as_str(), "1" | "true" | "True") => "1",
        _ => "0",
    }
}

fn vk_web_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "vk.ru"
                    | "vk.com"
                    | "id.vk.ru"
                    | "id.vk.com"
                    | "login.vk.ru"
                    | "login.vk.com"
                    | "qr.vk.ru"
                    | "qr.vk.com"
            )
        )
}

#[cfg(test)]
mod tests {
    #[test]
    fn bootstrap_reads_only_the_assigned_object() {
        let html = r#"<script>console.log(window.init); window.init = {"auth":{"host_app_id":7913379}}; work();</script>"#;
        let init = super::session_init(html).unwrap();
        assert_eq!(init["auth"]["host_app_id"], 7913379);
    }

    #[test]
    fn callbacks_are_confined_to_vk_https() {
        for good in [
            "https://vk.ru/",
            "https://login.vk.com/?test=1",
            "https://qr.vk.ru/",
        ] {
            assert!(super::vk_web_host(&good.parse().unwrap()));
        }
        for bad in [
            "http://vk.ru/",
            "https://vk.ru.example.com/",
            "https://login.vk.ru:8443/",
            "https://account@login.vk.ru/",
        ] {
            assert!(!super::vk_web_host(&bad.parse().unwrap()));
        }
    }
}
