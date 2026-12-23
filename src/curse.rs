//! Запросы публичного каталога. Ключ может получить только официальный API.
use crate::config::Config;
use anyhow::{bail, Context, Result};
use reqwest::{Client, Response, StatusCode};
use std::time::Duration;

/// One catalog and one typed first page per content kind. No API key,
/// query text or raw HTTP responses are persisted in the cache.
pub struct SavedPage {
    file: std::path::PathBuf,
    tag: u64,
}

impl SavedPage {
    pub fn new(dir: &std::path::Path, kind: &str, typed: bool, key: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        let suffix = if typed { "search" } else { "browse" };
        Self {
            file: dir.join(format!("cf-{kind}-{suffix}.json")),
            tag: h.finish(),
        }
    }

    pub fn save(&self, page: &crate::mods::SearchPage) {
        let Ok(bytes) = serde_json::to_vec(&(self.tag, page)) else {
            return;
        };
        if bytes.len() > 1024 * 1024 {
            return;
        }
        let temp = self.file.with_extension(format!("{}.tmp", self.tag));
        if std::fs::write(&temp, bytes).is_err() || std::fs::rename(&temp, &self.file).is_err() {
            let _ = std::fs::remove_file(temp);
        }
    }

    pub fn load(&self) -> Option<crate::mods::SearchPage> {
        let meta = self.file.metadata().ok()?;
        if meta.len() > 1024 * 1024
            || meta.modified().ok()?.elapsed().ok()? > Duration::from_secs(7 * 86400)
        {
            return None;
        }
        let (tag, page): (u64, crate::mods::SearchPage) =
            serde_json::from_slice(&std::fs::read(&self.file).ok()?).ok()?;
        (tag == self.tag && !page.hits.is_empty()).then_some(page)
    }
}

const API: &str = "https://api.curseforge.com/v1";
const MIRROR: &str = "https://api.curse.tools/v1";

pub async fn get(client: &Client, cfg: &Config, path: &str) -> Result<Response> {
    send(client, cfg.cf_api_key.trim(), API, MIRROR, path, None).await
}

pub async fn post(
    client: &Client,
    cfg: &Config,
    path: &str,
    data: serde_json::Value,
) -> Result<Response> {
    send(client, cfg.cf_api_key.trim(), API, MIRROR, path, Some(data)).await
}

// reqwest follows redirects by default. A custom x-api-key header must
// never follow a redirect, even when the response comes from the real API.
fn keyed_client() -> Result<&'static Client> {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .user_agent(concat!("SadLauncher/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(CLIENT.get_or_init(|| client))
}

async fn send(
    client: &Client,
    key: &str,
    api: &str,
    mirror: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<Response> {
    let request = |http: &Client, base: &str| {
        let url = format!("{base}{path}");
        let req = match &body {
            None => http.get(url),
            Some(data) => http.post(url).json(data),
        };
        req.header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(25))
    };
    if !key.is_empty() {
        let mut header = reqwest::header::HeaderValue::from_str(key)
            .context("Проверьте формат ключа CurseForge в настройках")?;
        header.set_sensitive(true);
        let reply = request(keyed_client()?, api)
            .header("x-api-key", header)
            .send()
            .await
            .context("Нет связи с API CurseForge")?;
        // Only public catalog data may fall back. Do not send a user's
        // fingerprints to a different service after an authorization error.
        if !matches!(
            reply.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) || path.starts_with("/fingerprints/")
        {
            return checked(reply, false);
        }
    }
    // Build a new request. An empty x-api-key is not anonymous on every gateway.
    let reply = request(client, mirror)
        .send()
        .await
        .context("Нет связи с зеркалом CurseForge")?;
    checked(reply, true)
}

fn checked(reply: Response, mirror: bool) -> Result<Response> {
    let status = reply.status();
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN if mirror =>
            bail!("Зеркало CurseForge отклонило запрос ({}). Повторите позже или укажите ключ API в настройках.", status.as_u16()),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN =>
            bail!("CurseForge отклонил запрос ({}). Проверьте ключ API в настройках.", status.as_u16()),
        StatusCode::TOO_MANY_REQUESTS => bail!("Слишком много запросов к CurseForge (429). Повторите позже."),
        code if !code.is_success() => bail!("CurseForge вернул ошибку HTTP {}. Повторите позже.", code.as_u16()),
        _ => Ok(reply),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn saved_page_is_bound_to_all_filters_and_ignores_corruption() {
        let dir = std::env::temp_dir().join(format!("sad-cf-page-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = SavedPage::new(&dir, "mod", true, "forge|1.20.1|jei");
        cache.save(&crate::mods::SearchPage {
            hits: vec![crate::mods::ModHit::default()],
            primary_len: 1,
        });
        assert_eq!(cache.load().unwrap().hits.len(), 1);
        assert!(SavedPage::new(&dir, "mod", true, "fabric|1.20.1|jei")
            .load()
            .is_none());
        std::fs::write(&cache.file, b"<html>403</html>").unwrap();
        assert!(cache.load().is_none());
        std::fs::remove_file(cache.file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    fn serve(status: u16) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let req = BufReader::new(&socket)
                .lines()
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            write!(
                socket,
                "HTTP/1.1 {status} test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .unwrap();
            req.to_ascii_lowercase()
        });
        (base, handle)
    }

    #[test]
    fn rejected_key_retries_public_search_once_without_the_header() {
        crate::net::rt().block_on(async {
            for status in [401, 403] {
                let (api, a) = serve(status);
                let (mirror, m) = serve(200);
                let path = "/mods/search?gameId=432&index=40";
                let r = send(
                    &crate::net::client(),
                    "test-only",
                    &api,
                    &mirror,
                    path,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(r.status(), 200);
                assert!(a.join().unwrap().contains("x-api-key: test-only"));
                let anonymous = m.join().unwrap();
                assert!(anonymous.contains("get /v1/mods/search?gameid=432&index=40 "));
                assert!(!anonymous.contains("x-api-key") && !anonymous.contains("test-only"));
            }
        });
    }

    #[test]
    fn anonymous_denial_and_rate_limit_are_actionable() {
        crate::net::rt().block_on(async {
            for status in [403, 429] {
                let (mirror, m) = serve(status);
                let e = send(&crate::net::client(), "", "", &mirror, "/mods/search", None)
                    .await
                    .unwrap_err();
                assert!(e.to_string().contains(&status.to_string()));
                assert!(!m.join().unwrap().contains("x-api-key"));
            }
            let (api, a) = serve(403);
            let e = send(
                &crate::net::client(),
                "test-only",
                &api,
                "",
                "/fingerprints/432",
                Some(serde_json::json!({})),
            )
            .await
            .unwrap_err();
            assert!(e.to_string().contains("403"));
            assert!(a.join().unwrap().starts_with("post "));
        });
    }
}
