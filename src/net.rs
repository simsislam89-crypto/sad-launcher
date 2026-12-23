//! One async runtime and one HTTP client for the whole launcher.
//! Connections and TLS sessions are pooled instead of re-handshaking on
//! every search, icon or file — the catalog feels instant because of it.
//! Every request made with `client()` must run on `rt()`.
//!
//! Downloads go through [`fetch_to`]: big files are split into parallel
//! byte ranges (like a download manager), every received byte is counted
//! in one global counter, and the UI turns that counter into «МБ/с».

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static BULK: OnceLock<reqwest::Client> = OnceLock::new();
/// Every byte received by downloads since start — the speed meter source.
static BYTES: AtomicU64 = AtomicU64::new(0);
/// Round-robin over [`small_file_client`] connections.
static NEXT_CONN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn rt() -> &'static tokio::runtime::Runtime {
    RT.get_or_init(|| {
        // Network work is IO-bound: 2–4 workers saturate any connection,
        // and each extra thread is memory the launcher keeps for nothing.
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 4);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .max_blocking_threads(8)
            .thread_stack_size(1024 * 1024)
            .thread_name("madrid-net")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// Shared client: compressed responses (gzip/br/zstd), keep-alive pool.
pub fn client() -> reqwest::Client {
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(format!(
                    "MinecraftLauncherMadrid/{} (Windows)",
                    crate::config::VERSION
                ))
                .connect_timeout(Duration::from_secs(12))
                .read_timeout(Duration::from_secs(40))
                .pool_max_idle_per_host(48)
                .pool_idle_timeout(Duration::from_secs(60))
                .tcp_nodelay(true)
                .tcp_keepalive(Duration::from_secs(30))
                // Bigger HTTP/2 flow-control windows on fast links: a single
                // stream is not capped at ~64 KB in flight.
                .http2_adaptive_window(true)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        })
        .clone()
}

/// HTTP/1.1-only client for the extra byte ranges of a big file.
///
/// Over HTTP/2 every request to a host is multiplexed onto ONE connection,
/// so eight «parallel» ranges shared one TCP window and downloaded no faster
/// than a single stream. Here each range gets its own connection — what a
/// download manager does. Must be used on [`rt()`] (its pool lives there).
pub fn bulk_client() -> reqwest::Client {
    BULK.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(format!(
                "MinecraftLauncherMadrid/{} (Windows)",
                crate::config::VERSION
            ))
            .http1_only()
            .connect_timeout(Duration::from_secs(12))
            .read_timeout(Duration::from_secs(40))
            .pool_max_idle_per_host(16)
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_nodelay(true)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
    .clone()
}

/// A few independent clients for thousands of small files (assets).
/// Each keeps its own HTTP/2 connection: one connection carried all 128
/// requests and its single TCP window capped small-file speed at
/// ~4–8 МБ/с while big files on parallel connections reached 17 МБ/с.
fn small_file_client(i: usize) -> reqwest::Client {
    static POOL: OnceLock<Vec<reqwest::Client>> = OnceLock::new();
    let pool = POOL.get_or_init(|| {
        (0..SMALL_FILE_CONNECTIONS)
            .map(|_| {
                reqwest::Client::builder()
                    .user_agent(format!(
                        "MinecraftLauncherMadrid/{} (Windows)",
                        crate::config::VERSION
                    ))
                    .connect_timeout(Duration::from_secs(12))
                    .read_timeout(Duration::from_secs(40))
                    .pool_idle_timeout(Duration::from_secs(30))
                    .tcp_nodelay(true)
                    .http2_adaptive_window(true)
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new())
            })
            .collect()
    });
    pool[i % pool.len()].clone()
}

/// Connections for small files (see [`small_file_client`]).
const SMALL_FILE_CONNECTIONS: usize = 12;

/// True when running on the shared runtime (where [`bulk_client`] may be
/// used); isolated runtimes (server bootstrap) keep their own client.
fn on_shared_rt() -> bool {
    match (tokio::runtime::Handle::try_current(), RT.get()) {
        (Ok(cur), Some(rt)) => cur.id() == rt.handle().id(),
        _ => false,
    }
}

/// Runs a background job on the shared runtime.
pub fn spawn<F>(fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    rt().spawn(fut);
}

/// Adds received bytes to the global meter.
pub fn count(bytes: usize) {
    BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}

/// Total bytes received so far (monotonic).
pub fn bytes_total() -> u64 {
    BYTES.load(Ordering::Relaxed)
}

/// Turns the global byte counter into a smoothed speed.
pub struct SpeedMeter {
    last_bytes: u64,
    last_at: std::time::Instant,
    /// Bytes per second, exponentially smoothed.
    pub bps: f64,
}

impl Default for SpeedMeter {
    fn default() -> Self {
        Self {
            last_bytes: bytes_total(),
            last_at: std::time::Instant::now(),
            bps: 0.0,
        }
    }
}

impl SpeedMeter {
    /// Samples at most every 400 ms; returns the smoothed speed.
    pub fn tick(&mut self) -> f64 {
        let elapsed = self.last_at.elapsed().as_secs_f64();
        if elapsed >= 0.4 {
            let now = bytes_total();
            let inst = now.saturating_sub(self.last_bytes) as f64 / elapsed;
            // Fast rise, slower fall: the number reads calm but honest.
            let k = if inst > self.bps { 0.6 } else { 0.3 };
            self.bps += (inst - self.bps) * k;
            if self.bps < 1024.0 && inst == 0.0 {
                self.bps = 0.0;
            }
            self.last_bytes = now;
            self.last_at = std::time::Instant::now();
        }
        self.bps
    }

    /// «12,4 МБ/с» / «640 КБ/с»; empty when idle.
    pub fn label(&self) -> String {
        speed_label(self.bps)
    }
}

pub fn speed_label(bps: f64) -> String {
    if bps < 1.0 {
        return String::new();
    }
    let kb = bps / 1024.0;
    if kb < 1000.0 {
        format!("{} КБ/с", kb.round() as u64)
    } else {
        format!("{:.1} МБ/с", kb / 1024.0).replace('.', ",")
    }
}

/// `name.jar` → `name.jar.part`: unique per target, never shared by two files.
pub fn part_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_owned();
    os.push(".part");
    PathBuf::from(os)
}

/// First range asked for: small files arrive whole in this one request.
const HEAD_CHUNK: u64 = 2 * 1024 * 1024;
/// Smallest extra segment worth its own connection.
const MIN_SEGMENT: u64 = 2 * 1024 * 1024;
/// Parallel connections per big file.
const MAX_SEGMENTS: u64 = 8;
/// …and per huge file (pack archives, 100+ МБ resource packs): one CDN
/// connection gives ~0,8–1 МБ/с here, so eight capped a 230 МБ archive at
/// ~6 МБ/с, and the last huge file of a pack crawled alone.
const MAX_SEGMENTS_HUGE: u64 = 16;
const HUGE_FILE: u64 = 48 * 1024 * 1024;
/// Extra range connections across all downloads at once. Assets start
/// with their biggest files, 128 in flight: without a cap every one of
/// them opened up to seven more connections (hundreds of TLS handshakes).
static SEGMENTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);

// Each concurrent transfer owns its staging file. Dropping a Tokio task
// (e.g. cancelling a pack) must clean up even without an error return.
pub(crate) struct StagingFile(pub PathBuf);

impl StagingFile {
    pub fn new(dest: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(dest.with_file_name(format!(".sad-{}-{id}.part", std::process::id())))
    }

    pub fn publish(mut self, dest: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.0, dest)?;
        self.0.clear();
        Ok(())
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Downloads `url` into `dest` as fast as the link allows.
///
/// One request asks for the first 2 MB as a range. If the server answers
/// with a range and the file is bigger, the rest is split into up to eight
/// parallel ranges written straight to their offsets. Servers without range
/// support simply stream the whole body. Interrupted segments resume where
/// they stopped. `progress(done, total)` is called a few times a second.
#[cfg(test)]
pub async fn fetch_to(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: Option<&AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<()> {
    fetch_checked(client, url, dest, cancel, progress, |_| Ok(())).await
}

pub async fn fetch_checked(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: Option<&AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    check: impl FnOnce(&Path) -> Result<()> + Send,
) -> Result<()> {
    if cancelled(cancel) {
        bail!("Отменено");
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = StagingFile::new(dest);
    fetch_inner(client, url, &tmp.0, cancel, progress).await?;
    check(&tmp.0)?;
    if cancelled(cancel) {
        bail!("Отменено");
    }
    tmp.publish(dest)?;
    Ok(())
}

fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

/// ForgeCDN has inconsistent range support. Minecraft resources already
/// run 128 files concurrently, splitting those again can stall large tracks.
pub fn ranges_supported(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else { return false };
    let host = url.host_str().unwrap_or("").trim_end_matches('.');
    !matches!(host, "forgecdn.net" | "curseforge.com" | "resources.download.minecraft.net")
        && !host.ends_with(".forgecdn.net") && !host.ends_with(".curseforge.com")
}

/// A cache may repeat the first range for later requests. Only use a 206
/// whose byte offsets, total length and (if present) body length agree.
fn range_total(resp: &reqwest::Response, start: u64, end: u64) -> Option<u64> {
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let value = resp.headers().get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    let (unit, range) = value.trim().split_once(' ')?;
    let (span, total) = range.split_once('/')?;
    let total = total.parse::<u64>().ok()?;
    let (first, last) = span.split_once('-')?;
    let last = last.parse::<u64>().ok()?;
    if !unit.eq_ignore_ascii_case("bytes")
        || start >= total
        || first.parse::<u64>().ok()? != start
        || last != end.min(total - 1)
        || resp.content_length().is_some_and(|len| len != last - start + 1)
    {
        return None;
    }
    Some(total)
}

async fn fetch_inner(
    client: &reqwest::Client,
    url: &str,
    tmp: &Path,
    cancel: Option<&AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<()> {
    // Extra ranges each on their own connection (see `bulk_client`); the
    // first request rotates over several HTTP/2 connections — with one,
    // every file of a pack or of the assets shared a single TCP window.
    let (head_client, seg_client) = if on_shared_rt() {
        (small_file_client(NEXT_CONN.fetch_add(1, Ordering::Relaxed)), bulk_client())
    } else {
        (client.clone(), client.clone())
    };
    let client = &head_client;
    fetch_inner_with(client, &seg_client, url, tmp, cancel, progress).await
}

async fn fetch_inner_with(
    client: &reqwest::Client,
    seg_client: &reqwest::Client,
    url: &str,
    tmp: &Path,
    cancel: Option<&AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<()> {
    if ranges_supported(url) {
        let ranged = client
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes=0-{}", HEAD_CHUNK - 1))
            // Ranges address raw bytes; a compressed body would break offsets.
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .with_context(|| format!("Запрос не прошёл: {url}"))?;
        if ranged.status().is_success()
            && save_response(ranged, seg_client, url, tmp, cancel, progress).await?
        {
            return Ok(());
        }
    }

    // A range was rejected, malformed or ignored mid-download. Drop all
    // segment writers and try exactly once with an ordinary full request.
    if cancelled(cancel) {
        bail!("Отменено");
    }
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("Запрос не прошёл: {url}"))?
        .error_for_status()?;
    if resp.status() != reqwest::StatusCode::OK {
        bail!("Сервер не вернул файл целиком (HTTP {})", resp.status());
    }
    save_response(resp, seg_client, url, tmp, cancel, progress).await?;
    Ok(())
}

/// False means byte ranges cannot be trusted and a full GET is needed.
async fn save_response(
    resp: reqwest::Response,
    seg_client: &reqwest::Client,
    url: &str,
    tmp: &Path,
    cancel: Option<&AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<bool> {
    let partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let total = if partial {
        let Some(total) = range_total(&resp, 0, HEAD_CHUNK - 1) else {
            return Ok(false);
        };
        total
    } else if resp.status() == reqwest::StatusCode::OK {
        resp.content_length().unwrap_or(0)
    } else {
        return Ok(false);
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(tmp)?;
    if partial && total > HEAD_CHUNK {
        file.set_len(total)?;
    }
    let done = AtomicU64::new(0);
    let mut head_written = 0u64;

    // Body of the first response: the head range, or the whole file.
    let limit = partial.then_some(total.min(HEAD_CHUNK));
    let head = write_stream(resp, &file, 0, limit, &done, cancel, &mut head_written);

    if !(partial && total > HEAD_CHUNK) {
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        tokio::pin!(head);
        loop {
            tokio::select! {
                res = &mut head => { res?; break; }
                _ = ticker.tick() => progress(done.load(Ordering::Relaxed), total),
            }
        }
        progress(done.load(Ordering::Relaxed), total);
        if total > 0 && done.load(Ordering::Relaxed) < total {
            bail!("Файл пришёл не целиком: {url}");
        }
        return Ok(true);
    }

    // Split the rest into parallel ranges.
    let client = seg_client;
    let rest = total - HEAD_CHUNK;
    let max = if total >= HUGE_FILE { MAX_SEGMENTS_HUGE } else { MAX_SEGMENTS };
    let parts = (rest / MIN_SEGMENT).clamp(1, max - 1);
    let size = rest.div_ceil(parts);
    let mut tasks = futures_util::stream::FuturesUnordered::new();
    tasks.push(futures_util::future::Either::Left(async { head.await.map(|_| true) }));
    let mut start = HEAD_CHUNK;
    while start < total {
        let end = start.saturating_add(size).min(total);
        tasks.push(futures_util::future::Either::Right(fetch_segment(
            client, url, &file, start..end, total, &done, cancel,
        )));
        start = end;
    }
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            next = tasks.next() => match next {
                Some(res) => if !res? { return Ok(false); },
                None => break,
            },
            _ = ticker.tick() => progress(done.load(Ordering::Relaxed), total),
        }
    }
    progress(done.load(Ordering::Relaxed), total);
    if done.load(Ordering::Relaxed) < total {
        bail!("Файл пришёл не целиком: {url}");
    }
    Ok(true)
}

/// One byte range, resumed after a dropped link.
async fn fetch_segment(
    client: &reqwest::Client,
    url: &str,
    file: &std::fs::File,
    range: std::ops::Range<u64>,
    total: u64,
    done: &AtomicU64,
    cancel: Option<&AtomicBool>,
) -> Result<bool> {
    let _slot = SEGMENTS.acquire().await?;
    let (start, end) = (range.start, range.end - 1);
    let want = end - start + 1;
    let mut got = 0u64;
    let mut attempt = 0u32;
    while got < want {
        if cancelled(cancel) {
            bail!("Отменено");
        }
        attempt += 1;
        let from = start + got;
        let mut written = 0u64;
        let res = async {
            let resp = client
                .get(url)
                .header(reqwest::header::RANGE, format!("bytes={from}-{end}"))
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .send()
                .await?;
            if range_total(&resp, from, end) != Some(total) {
                return Ok(false);
            }
            write_stream(resp, file, from, Some(end - from + 1), done, cancel, &mut written).await?;
            Ok(true)
        }
        .await;
        // Whatever arrived before a drop stays on disk; resume after it.
        got += written;
        if let Err(e) = res {
            if cancelled(cancel) || attempt >= 5 {
                return Err(e);
            }
            tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
        } else if matches!(res, Ok(false)) {
            return Ok(false);
        } else if written == 0 {
            bail!("Часть файла пустая: {url}");
        } else if got < want && attempt >= 5 {
            bail!("Часть файла пришла не целиком: {url}");
        }
    }
    Ok(true)
}

/// Streams a body into `file` at `offset`. Returns bytes written.
async fn write_stream(
    resp: reqwest::Response,
    file: &std::fs::File,
    offset: u64,
    limit: Option<u64>,
    done: &AtomicU64,
    cancel: Option<&AtomicBool>,
    written: &mut u64,
) -> Result<u64> {
    let capacity = resp.content_length().unwrap_or(256 * 1024).min(256 * 1024) as usize;
    let mut stream = resp.bytes_stream();
    let mut pos = offset;
    let mut buf: Vec<u8> = Vec::with_capacity(capacity);
    let mut buf_at = offset;
    let max = limit.map(|l| offset + l);
    while let Some(chunk) = stream.next().await {
        let mut chunk = chunk?;
        if let Some(max) = max {
            let room = max.saturating_sub(pos) as usize;
            if chunk.len() > room {
                chunk.truncate(room);
            }
        }
        count(chunk.len());
        pos += chunk.len() as u64;
        buf.extend_from_slice(&chunk);
        if buf.len() >= 256 * 1024 {
            write_at(file, &buf, buf_at)?;
            let n = buf.len() as u64;
            done.fetch_add(n, Ordering::Relaxed);
            *written += n;
            buf_at = pos;
            buf.clear();
        }
        if cancelled(cancel) {
            bail!("Отменено");
        }
        if max.map(|m| pos >= m).unwrap_or(false) {
            break;
        }
    }
    if !buf.is_empty() {
        write_at(file, &buf, buf_at)?;
        let n = buf.len() as u64;
        done.fetch_add(n, Ordering::Relaxed);
        *written += n;
    }
    Ok(pos - offset)
}

/// Positional write shared by parallel range downloads: no seek, so several
/// threads can fill one file. (`seek_write` / `write_at` per OS.)
fn write_at(file: &std::fs::File, mut data: &[u8], mut offset: u64) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    while !data.is_empty() {
        #[cfg(windows)]
        let n = file.seek_write(data, offset)?;
        #[cfg(unix)]
        let n = file.write_at(data, offset)?;
        if n == 0 {
            bail!("Диск не принимает запись");
        }
        data = &data[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: &str, headers: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len())
    }

    /// Exercise reqwest, the filesystem and cancellation-safe replacement on loopback.
    async fn download(replies: Vec<String>) -> (Result<()>, Vec<u8>, Vec<String>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut lines = BufReader::new(&mut socket).lines();
                let mut range = String::new();
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: ") {
                        range = value.to_owned();
                    }
                }
                tx.send(range).unwrap();
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let dir = std::env::temp_dir().join(format!("Sad тест {}-{}", std::process::id(), addr.port()));
        std::fs::create_dir(&dir).unwrap();
        let dest = dir.join("архив 1.zip");
        std::fs::write(&dest, b"old").unwrap();
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
        let result = fetch_to(&client, &format!("http://{addr}/file"), &dest, None, &mut |_, _| {}).await;
        server.abort();
        let data = std::fs::read(&dest).unwrap();
        std::fs::remove_file(dest).unwrap();
        std::fs::remove_dir(dir).unwrap(); // No temporary files left behind.
        (result, data, rx.try_iter().collect())
    }

    #[tokio::test]
    async fn invalid_first_range_never_becomes_a_complete_file() {
        for header in ["", "Content-Range: bytes 0-2/*\r\n", "Content-Range: bytes 1-3/4\r\n"] {
            let (result, data, requests) = download(vec![
                response("206 Partial Content", header, "bad"),
                response("200 OK", "", "good"),
            ]).await;
            result.unwrap();
            assert_eq!(data, b"good");
            assert_eq!(requests, ["bytes=0-2097151", ""]);
        }
    }

    #[tokio::test]
    async fn partial_or_interrupted_plain_response_preserves_previous_file() {
        for reply in [
            response("206 Partial Content", "Content-Range: bytes 0-2/4\r\n", "bad"),
            response("200 OK", "", "bad").replace("Length: 3", "Length: 4"),
            response("204 No Content", "", ""),
        ] {
            let (result, data, _) = download(vec![response("416 Range Not Satisfiable", "", ""), reply]).await;
            assert!(result.is_err());
            assert_eq!(data, b"old");
        }
    }

    #[tokio::test]
    async fn wrong_offset_or_ignored_segment_restarts_without_ranges() {
        let head = response("206 Partial Content", "Content-Range: bytes 0-2097151/2097155\r\n", &"a".repeat(HEAD_CHUNK as usize));
        for reply in [
            response("206 Partial Content", "Content-Range: bytes 0-2/2097155\r\n", "bad"),
            response("206 Partial Content", "Content-Range: bytes 2097152-2097154/2097157\r\n", "bad"),
            response("200 OK", "", "new"),
        ] {
            let (result, data, requests) = download(vec![head.clone(), reply, response("200 OK", "", "full")]).await;
            result.unwrap();
            assert_eq!(data.len(), 4);
            assert_eq!(data, b"full");
            assert_eq!(requests, ["bytes=0-2097151", "bytes=2097152-2097154", ""]);
        }
    }

    #[tokio::test]
    async fn whole_200_and_retried_206_write_exactly_the_requested_bytes() {
        let (result, data, requests) = download(vec![response("200 OK", "", "whole")]).await;
        result.unwrap();
        assert_eq!(data, b"whole");
        assert_eq!(requests.len(), 1);

        let head = "a".repeat(HEAD_CHUNK as usize);
        let tail = response("206 Partial Content", "Content-Range: bytes 2097152-2097154/2097155\r\n", "end");
        let (result, data, requests) = download(vec![
            response("206 Partial Content", "Content-Range: bytes 0-2097151/2097155\r\n", &head),
            tail.trim_end_matches("nd").to_owned(), // connection drops after one byte
            tail,
        ]).await;
        result.unwrap();
        assert_eq!(data.len(), head.len() + 3);
        assert!(data.starts_with(head.as_bytes()) && data.ends_with(b"end"));
        assert_eq!(requests.len(), 3);
        assert!(requests[2].starts_with("bytes=209715"));
    }

    #[tokio::test]
    async fn dropping_a_download_cleans_only_its_own_temporary_file() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nx").await.unwrap();
            std::future::pending::<()>().await;
        });
        let dir = std::env::temp_dir().join(format!("Sad abort {}-{}", std::process::id(), addr.port()));
        std::fs::create_dir(&dir).unwrap();
        let dest = dir.join("test.zip");
        let other = part_path(&dest);
        std::fs::write(&other, b"other").unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/file");
        let started = tokio::sync::Notify::new();
        let mut progress = |_, _| started.notify_one();
        tokio::select! {
            result = fetch_to(&client, &url, &dest, None, &mut progress) => panic!("{result:?}"),
            result = tokio::time::timeout(Duration::from_secs(3), started.notified()) => result.unwrap(),
        }
        server.abort();
        let other_bytes = std::fs::read(&other).unwrap();
        std::fs::remove_file(other).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!(other_bytes, b"other");
    }

    #[test]
    fn speed_label_units() {
        assert_eq!(speed_label(0.0), "");
        assert_eq!(speed_label(512.0 * 1024.0), "512 КБ/с");
        assert_eq!(speed_label(12.4 * 1024.0 * 1024.0), "12,4 МБ/с");
    }

    #[test]
    fn curseforge_cdn_is_never_ranged() {
        assert!(!ranges_supported("https://edge.forgecdn.net/files/1/2/a.jar"));
        assert!(!ranges_supported("https://www.curseforge.com/api/v1/mods/1/files/2/download"));
        assert!(!ranges_supported("https://EDGE.FORGECDN.NET:443/files/a.zip"));
        assert!(!ranges_supported("https://resources.download.minecraft.net/00/abc"));
        assert!(ranges_supported("https://anotherforgecdn.net/path"));
        assert!(ranges_supported("https://cdn.modrinth.com/data/x/a.jar"));
        assert!(ranges_supported("https://piston-data.mojang.com/v1/objects/x/client.jar"));
    }

    /// `cargo test --release live_small_files_speed -- --ignored --nocapture`:
    /// 600 Minecraft asset objects (the «thousands of tiny files» phase)
    /// through one shared HTTP/2 connection vs. many HTTP/1.1 connections.
    #[test]
    #[ignore]
    fn live_small_files_speed() {
        use std::sync::Arc;
        rt().block_on(async {
            let c = client();
            let manifest: serde_json::Value = c
                .get("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json")
                .send().await.unwrap().json().await.unwrap();
            let v = manifest["versions"].as_array().unwrap().iter()
                .find(|v| v["id"] == "1.20.1").unwrap()["url"].as_str().unwrap().to_string();
            let vj: serde_json::Value = c.get(v).send().await.unwrap().json().await.unwrap();
            let idx: serde_json::Value = c.get(vj["assetIndex"]["url"].as_str().unwrap())
                .send().await.unwrap().json().await.unwrap();
            let hashes: Vec<String> = idx["objects"].as_object().unwrap().values()
                .filter_map(|o| o["hash"].as_str().map(String::from)).collect();
            for (round, chunk) in hashes.chunks(600).take(4).enumerate() {
                let h1 = round % 2 == 1;
                let name = if h1 { "h1-pool" } else { "h2-shared" };
                let dir = std::env::temp_dir().join(format!("sad-small-{round}"));
                let _ = std::fs::remove_dir_all(&dir);
                let cl = if h1 { bulk_client() } else { client() };
                let conc: usize = std::env::var("MADRID_CONC").ok().and_then(|v| v.parse().ok()).unwrap_or(64);
                let sem = Arc::new(tokio::sync::Semaphore::new(conc));
                let before = bytes_total();
                let t = std::time::Instant::now();
                let mut set = tokio::task::JoinSet::new();
                for h in chunk.iter().cloned() {
                    let cl = cl.clone();
                    let dest = dir.join(&h[..2]).join(&h);
                    let permit = sem.clone().acquire_owned().await.unwrap();
                    set.spawn(async move {
                        let _p = permit;
                        let url = format!("https://resources.download.minecraft.net/{}/{}", &h[..2], h);
                        let _ = fetch_to(&cl, &url, &dest, None, &mut |_, _| {}).await;
                    });
                }
                while set.join_next().await.is_some() {}
                let mb = (bytes_total() - before) as f64 / 1048576.0;
                let secs = t.elapsed().as_secs_f64();
                println!("{name:10} round {round}: 600 files, {mb:.1} MB in {secs:.2}s = {:.1} MB/s, {:.0} files/s", mb / secs, 600.0 / secs);
                let _ = std::fs::remove_dir_all(&dir);
            }
        });
    }

    /// `cargo test live_range_speed -- --ignored --nocapture`: one big file
    /// through the HTTP/2 client vs. per-range HTTP/1.1 connections.
    #[test]
    #[ignore]
    fn live_range_speed() {
        let url = std::env::var("MADRID_SPEED_URL").unwrap_or_else(|_| {
            // Minecraft 1.20.1 client.jar, ~23 MB.
            "https://piston-data.mojang.com/v1/objects/0c3ec587af28e5a785c0b4a7b8a30f9a8f78f838/client.jar".into()
        });
        let dir = std::env::temp_dir().join("sad-range-speed");
        let _ = std::fs::create_dir_all(&dir);
        for round in 0..2 {
            for (name, h1) in [("h2-shared", false), ("h1-ranges", true)] {
                let dest = dir.join(format!("{name}-{round}.bin"));
                let _ = std::fs::remove_file(&dest);
                let url = url.clone();
                let started = std::time::Instant::now();
                let res = rt().block_on(async move {
                    let main = client();
                    if h1 {
                        fetch_to(&main, &url, &dest, None, &mut |_, _| {}).await.map(|_| dest)
                    } else {
                        // Old behaviour: segments on the shared HTTP/2 client.
                        fetch_inner_with(&main, &main, &url, &part_path(&dest), None, &mut |_, _| {})
                            .await
                            .map(|_| part_path(&dest))
                    }
                });
                let path = res.expect("download");
                let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let secs = started.elapsed().as_secs_f64();
                println!("{name:10} round {round}: {:.1} MB in {secs:.2}s = {:.1} MB/s", len as f64 / 1048576.0, len as f64 / 1048576.0 / secs);
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    #[test]
    fn part_path_appends() {
        assert_eq!(part_path(Path::new("a/b.jar")), PathBuf::from("a/b.jar.part"));
    }
}
