//! Loopback Minecraft session service for offline Open-to-LAN play.
//!
//! When offline players open a singleplayer world to LAN («Открыть для сети»),
//! Minecraft 1.20+ / 26.x defaults to online-mode verification unless the client
//! and integrated server use a responsive session endpoint (`minecraft.api.session.host`
//! or `minecraft.api.discovery.host`). This tiny loopback-only HTTP/1.1 server on
//! `127.0.0.1:0` accepts `/session/minecraft/join` and `/hasJoined` using the
//! launcher's deterministic offline UUIDs so friends avoid `Invalid session`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::OnceLock;
use std::time::Duration;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;

static SESSION_PORT: OnceLock<Option<u16>> = OnceLock::new();

/// Ensures the loopback session HTTP server is running and returns its TCP port.
pub fn port() -> Option<u16> {
    *SESSION_PORT.get_or_init(|| start_server().ok())
}

fn start_server() -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::Builder::new()
        .name("sad-session-http".into())
        .spawn(move || serve_loop(listener, port))?;
    Ok(port)
}

fn serve_loop(listener: TcpListener, port: u16) {
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let _ = handle_connection(stream, port);
        });
    }
}

fn handle_connection(stream: TcpStream, port: u16) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 || request_line.len() > MAX_HEADER_BYTES {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method.is_empty() || target.is_empty() {
        write_response(&mut writer, "400 Bad Request", "text/plain; charset=utf-8", b"bad request")?;
        return Ok(());
    }

    let mut header_bytes = request_line.len();
    let mut content_len = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        header_bytes += n;
        if n == 0 || line == "\r\n" || line == "\n" || header_bytes > MAX_HEADER_BYTES {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().unwrap_or(0).min(MAX_BODY_BYTES);
            }
        }
    }
    if content_len > 0 {
        let mut drain = vec![0u8; content_len];
        let _ = reader.read_exact(&mut drain);
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (status, content_type, body) = route_request(method, path, query, port);
    write_response(&mut writer, status, content_type, &body)
}

fn write_response(
    writer: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = if body.is_empty() {
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    } else {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
    };
    writer.write_all(head.as_bytes())?;
    if !body.is_empty() {
        writer.write_all(body)?;
    }
    writer.flush()
}

fn route_request(method: &str, path: &str, query: &str, port: u16) -> (&'static str, &'static str, Vec<u8>) {
    if method.eq_ignore_ascii_case("POST") && path == "/session/minecraft/join" {
        return ("204 No Content", "application/json", Vec::new());
    }
    if method.eq_ignore_ascii_case("GET") && path == "/session/minecraft/hasJoined" {
        let username = query_param(query, "username");
        if username.is_empty() {
            return ("204 No Content", "application/json", Vec::new());
        }
        let id = crate::minecraft::offline_uuid(&username).replace('-', "");
        let payload = serde_json::json!({
            "id": id,
            "name": username,
            "properties": [],
            "profileActions": [],
        });
        return ("200 OK", "application/json", payload.to_string().into_bytes());
    }
    if method.eq_ignore_ascii_case("GET") && path.starts_with("/session/minecraft/profile/") {
        return ("204 No Content", "application/json", Vec::new());
    }
    if method.eq_ignore_ascii_case("GET")
        && matches!(path, "/discovery" | "/discovery/minecraft/client" | "/minecraft/client")
    {
        let base = format!("http://127.0.0.1:{port}");
        let discovery = serde_json::json!({
            "environment": "prod",
            "product": "minecraft",
            "discovery": {
                "authentication": {
                    "endpoints": {
                        "getPublicKeys": { "uri": "https://api.minecraftservices.com/publickeys" },
                        "loginXbox": { "uri": "https://api.minecraftservices.com/authentication/login_with_xbox" }
                    }
                },
                "session": {
                    "endpoints": {
                        "getProfileById": { "uri": format!("{base}/session/minecraft/profile/{{profileId}}") },
                        "verify": { "uri": format!("{base}/session/minecraft/hasJoined") },
                        "join": { "uri": format!("{base}/session/minecraft/join") }
                    }
                },
                "player": {
                    "endpoints": {
                        "updatePresence": { "uri": "https://api.minecraftservices.com/presence" },
                        "sendReport": { "uri": "https://api.minecraftservices.com/player/report" },
                        "getAttributes": { "uri": "https://api.minecraftservices.com/player/attributes" },
                        "getFriends": { "uri": "https://api.minecraftservices.com/friends" },
                        "getCertificates": { "uri": "https://api.minecraftservices.com/player/certificates" },
                        "updateAttributes": { "uri": "https://api.minecraftservices.com/player/attributes" },
                        "updateFriends": { "uri": "https://api.minecraftservices.com/friends" },
                        "getBlocklist": { "uri": "https://api.minecraftservices.com/privacy/blocklist" }
                    }
                },
                "profiles": {
                    "endpoints": {
                        "getManyByName": { "uri": "https://api.mojang.com/profiles/minecraft" },
                        "getByName": { "uri": "https://api.mojang.com/users/profiles/minecraft/{name}" },
                        "getTexture": { "validUris": ["https://textures.minecraft.net/texture/{textureId}", "http://textures.minecraft.net/texture/{textureId}"] }
                    }
                },
                "telemetry": {
                    "endpoints": {
                        "sendEvents": { "uri": "https://api.minecraftservices.com/events" }
                    }
                }
            }
        });
        return ("200 OK", "application/json", discovery.to_string().into_bytes());
    }
    ("404 Not Found", "text/plain; charset=utf-8", b"not found".to_vec())
}

fn query_param(query: &str, name: &str) -> String {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return crate::mods::percent_decode(v);
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_roundtrip(port: u16, req: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(req).unwrap();
        s.flush().unwrap();
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[test]
    fn session_server_handles_join_has_joined_discovery_and_garbage() {
        let port = port().expect("session port");

        // 1. POST /join -> 204
        let join_body = r#"{"accessToken":"0","selectedProfile":"123","serverId":"abc"}"#;
        let join_req = format!(
            "POST /session/minecraft/join HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            join_body.len(),
            join_body
        );
        let r_join = http_roundtrip(port, join_req.as_bytes());
        assert!(r_join.starts_with("HTTP/1.1 204 No Content"), "join resp: {r_join}");

        // 2. GET /hasJoined with UTF-8 Cyrillic username -> 200 JSON matching offline_uuid
        let r_has = http_roundtrip(
            port,
            format!("GET /session/minecraft/hasJoined?username=%D0%98%D0%B3%D1%80%D0%BE%D0%BA&serverId=abc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_has.starts_with("HTTP/1.1 200 OK"), "hasJoined resp: {r_has}");
        let body = r_has.split("\r\n\r\n").nth(1).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        let expected_id = crate::minecraft::offline_uuid("Игрок").replace('-', "");
        assert_eq!(parsed["id"].as_str(), Some(expected_id.as_str()));
        assert_eq!(parsed["name"].as_str(), Some("Игрок"));

        // 3. GET /hasJoined without username -> 204
        let r_empty = http_roundtrip(
            port,
            format!("GET /session/minecraft/hasJoined?serverId=abc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_empty.starts_with("HTTP/1.1 204 No Content"));

        // 4. GET /profile/... -> 204
        let r_prof = http_roundtrip(
            port,
            format!("GET /session/minecraft/profile/{expected_id}?unsigned=false HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_prof.starts_with("HTTP/1.1 204 No Content"));

        // 5. GET /discovery -> valid Mojang 26.x discovery JSON pointing session endpoints to loopback
        let r_disc = http_roundtrip(
            port,
            format!("GET /discovery/minecraft/client HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_disc.starts_with("HTTP/1.1 200 OK"));
        let disc_json: serde_json::Value = serde_json::from_str(r_disc.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            disc_json["discovery"]["session"]["endpoints"]["verify"]["uri"].as_str(),
            Some(format!("http://127.0.0.1:{port}/session/minecraft/hasJoined").as_str())
        );

        // 6. Malformed garbage request must not crash server; subsequent valid request still works.
        let _ = http_roundtrip(port, b"NOT_HTTP\r\n\r\n");
        let r_after = http_roundtrip(
            port,
            format!("GET /session/minecraft/hasJoined?username=Steve&serverId=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_after.starts_with("HTTP/1.1 200 OK"));
    }
}
