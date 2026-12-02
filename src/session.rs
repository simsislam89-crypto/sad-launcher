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

fn route_request(method: &str, raw_path: &str, query: &str, port: u16) -> (&'static str, &'static str, Vec<u8>) {
    let path = if raw_path.len() > 1 {
        raw_path.trim_end_matches('/')
    } else {
        raw_path
    };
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
    if method.eq_ignore_ascii_case("GET") && path == "/player/attributes" {
        let body = br#"{"privileges":{"onlineChat":{"enabled":true},"multiplayerServer":{"enabled":true},"multiplayerRealms":{"enabled":false},"telemetry":{"enabled":false},"optionalTelemetry":{"enabled":false}}}"#;
        return ("200 OK", "application/json", body.to_vec());
    }
    if method.eq_ignore_ascii_case("GET") && path == "/privacy/blocklist" {
        return ("200 OK", "application/json", br#"{"blockedProfiles":[]}"#.to_vec());
    }
    if method.eq_ignore_ascii_case("GET") && path == "/publickeys" {
        let body = br#"{"profilePropertyKeys":[],"playerCertificateKeys":[],"authenticationKeys":[]}"#;
        return ("200 OK", "application/json", body.to_vec());
    }
    if method.eq_ignore_ascii_case("POST") && path == "/player/certificates" {
        return ("204 No Content", "application/json", Vec::new());
    }
    if method.eq_ignore_ascii_case("GET") && path == "/minecraft/profile" {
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
                        "getPublicKeys": { "uri": format!("{base}/publickeys") },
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
                        "getAttributes": { "uri": format!("{base}/player/attributes") },
                        "getFriends": { "uri": "https://api.minecraftservices.com/friends" },
                        "getCertificates": { "uri": format!("{base}/player/certificates") },
                        "updateAttributes": { "uri": format!("{base}/player/attributes") },
                        "updateFriends": { "uri": "https://api.minecraftservices.com/friends" },
                        "getBlocklist": { "uri": format!("{base}/privacy/blocklist") }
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

        // 5. GET /discovery -> valid Mojang 26.x discovery JSON pointing session + services to loopback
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
        assert_eq!(
            disc_json["discovery"]["player"]["endpoints"]["getAttributes"]["uri"].as_str(),
            Some(format!("http://127.0.0.1:{port}/player/attributes").as_str())
        );

        // 5b. Services endpoints + trailing slash normalization
        let r_attr = http_roundtrip(
            port,
            format!("GET /player/attributes HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_attr.starts_with("HTTP/1.1 200 OK"), "attr: {r_attr}");
        let attr_json: serde_json::Value = serde_json::from_str(r_attr.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(attr_json["privileges"]["multiplayerServer"]["enabled"].as_bool(), Some(true));

        let r_blk = http_roundtrip(
            port,
            format!("GET /privacy/blocklist HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_blk.starts_with("HTTP/1.1 200 OK"));

        let r_keys = http_roundtrip(
            port,
            format!("GET /publickeys HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_keys.starts_with("HTTP/1.1 200 OK"));

        let r_slash = http_roundtrip(
            port,
            format!("GET /session/minecraft/hasJoined/?username=Steve&serverId=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_slash.starts_with("HTTP/1.1 200 OK"));

        // 6. Malformed garbage request must not crash server; subsequent valid request still works.
        let _ = http_roundtrip(port, b"NOT_HTTP\r\n\r\n");
        let r_after = http_roundtrip(
            port,
            format!("GET /session/minecraft/hasJoined?username=Steve&serverId=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        );
        assert!(r_after.starts_with("HTTP/1.1 200 OK"));
    }

    /// Real E2E test against our actual Rust `session::port()` HTTP server:
    /// boots installed Forge 1.20.1-47.4.28 server (`online-mode=true`) and joins with
    /// installed offline Minecraft 1.20.1 client, verifying zero `Invalid session`,
    /// zero `Failed to verify username`, and zero `Failed to verify authentication (401)`.
    /// `cargo test session::tests::live_1201_online_mode_server_accepts_offline_client -- --ignored --nocapture`
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_1201_online_mode_server_accepts_offline_client() {
        use std::io::BufRead;
        use std::process::{Child, Stdio};
        use std::sync::{Arc, Mutex};

        struct Cleanup {
            tmp: std::path::PathBuf,
            srv_libs: std::path::PathBuf,
            srv: Option<Child>,
            cli: Option<Child>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for c in [&mut self.cli, &mut self.srv] {
                    if let Some(mut ch) = c.take() {
                        let _ = ch.kill();
                        let _ = ch.wait();
                    }
                }
                let _ = crate::platform::hidden_command("cmd")
                    .args(["/c", "rmdir", &self.srv_libs.display().to_string()])
                    .output();
                let _ = std::fs::remove_dir_all(&self.tmp);
            }
        }

        let sport = port().expect("session port");
        let cfg = crate::config::load();
        let java = crate::java::pick_fitting(&cfg.java_path, 17, crate::loader::Loader::Forge)
            .expect("Java 17 installed");
        let srv_src_libs = cfg.server_dir().join("libraries");
        let win_args = srv_src_libs.join("net/minecraftforge/forge/1.20.1-47.4.28/win_args.txt");
        assert!(win_args.is_file(), "win_args.txt missing at {}", win_args.display());

        let mc_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let tmp = std::env::temp_dir().join(format!("sad-live-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let srv_dir = tmp.join("srv");
        let cli_dir = tmp.join("cli");
        std::fs::create_dir_all(&srv_dir).unwrap();
        std::fs::create_dir_all(&cli_dir).unwrap();

        let srv_libs = srv_dir.join("libraries");
        let mut guard = Cleanup {
            tmp: tmp.clone(),
            srv_libs: srv_libs.clone(),
            srv: None,
            cli: None,
        };

        let mk = crate::platform::hidden_command("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &srv_libs.display().to_string(),
                &srv_src_libs.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(mk.status.success(), "mklink failed");

        std::fs::write(srv_dir.join("eula.txt"), "eula=true\n").unwrap();
        std::fs::write(
            srv_dir.join("server.properties"),
            format!("online-mode=true\nserver-port={mc_port}\nmax-players=5\nlevel-type=minecraft\\:flat\nspawn-protection=0\n"),
        )
        .unwrap();

        let api_flags = vec![
            "-Dminecraft.api.auth.host=https://authserver.mojang.com".to_string(),
            "-Dminecraft.api.account.host=https://api.mojang.com".to_string(),
            format!("-Dminecraft.api.session.host=http://127.0.0.1:{sport}"),
            format!("-Dminecraft.api.services.host=http://127.0.0.1:{sport}"),
            format!("-Dminecraft.api.discovery.host=http://127.0.0.1:{sport}/discovery"),
        ];

        let mut srv_cmd = crate::platform::hidden_command(&java.path);
        srv_cmd
            .current_dir(&srv_dir)
            .args(["-Xmx1024M", "-Xms512M"])
            .args(&api_flags)
            .arg(format!("@{}", win_args.display()))
            .arg("nogui")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut srv_child = srv_cmd.spawn().expect("spawn forge server");
        let srv_out = srv_child.stdout.take().unwrap();
        let srv_err = srv_child.stderr.take().unwrap();
        guard.srv = Some(srv_child);

        let srv_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        for r in [Box::new(srv_out) as Box<dyn Read + Send>, Box::new(srv_err)] {
            let lines = srv_lines.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(r).lines().map_while(Result::ok) {
                    if line.contains("Done (")
                        || line.contains("Environment:")
                        || line.contains("UUID of player")
                        || line.contains("joined the game")
                        || line.contains("Failed")
                        || line.contains("lost connection")
                    {
                        println!("SRV: {line}");
                    }
                    lines.lock().unwrap().push(line);
                }
            });
        }

        let t0 = std::time::Instant::now();
        let mut ready = false;
        while t0.elapsed() < Duration::from_secs(45) {
            if srv_lines.lock().unwrap().iter().any(|l| l.contains("Done (")) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        assert!(ready, "server did not finish starting in 45s");

        let game_dir = cfg.game_dir();
        let vtext = std::fs::read_to_string(game_dir.join("versions/1.20.1/1.20.1.json")).unwrap();
        let vj: serde_json::Value = serde_json::from_str(&vtext).unwrap();
        let mut cp: Vec<String> = Vec::new();
        if let Some(libs) = vj["libraries"].as_array() {
            for lib in libs {
                let mut allow = true;
                if let Some(rules) = lib["rules"].as_array() {
                    allow = false;
                    for r in rules {
                        let os = r["os"]["name"].as_str();
                        if os.is_none() || os == Some("windows") {
                            allow = r["action"].as_str() == Some("allow");
                        }
                    }
                }
                if !allow {
                    continue;
                }
                if let Some(rel) = lib["downloads"]["artifact"]["path"].as_str() {
                    let p = game_dir.join("libraries").join(rel);
                    if p.is_file() {
                        cp.push(p.display().to_string());
                    }
                }
            }
        }
        cp.push(game_dir.join("versions/1.20.1/1.20.1.jar").display().to_string());

        let uuid_hex = crate::minecraft::offline_uuid("OfflineFriend").replace('-', "");
        let mut cli_cmd = crate::platform::hidden_command(&java.path);
        cli_cmd
            .current_dir(&cli_dir)
            .args(["-Xmx1024M", "-Xms512M"])
            .args(&api_flags)
            .arg(format!(
                "-Djava.library.path={}",
                game_dir.join("versions/1.20.1/natives").display()
            ))
            .arg("-cp")
            .arg(cp.join(";"))
            .arg(vj["mainClass"].as_str().unwrap())
            .args([
                "--username",
                "OfflineFriend",
                "--version",
                "1.20.1",
                "--gameDir",
                &cli_dir.display().to_string(),
                "--assetsDir",
                &game_dir.join("assets").display().to_string(),
                "--assetIndex",
                vj["assetIndex"]["id"].as_str().unwrap(),
                "--uuid",
                &uuid_hex,
                "--accessToken",
                "0",
                "--userType",
                "legacy",
                "--versionType",
                "release",
                "--quickPlayMultiplayer",
                &format!("127.0.0.1:{mc_port}"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut cli_child = cli_cmd.spawn().expect("spawn offline client");
        let cli_out = cli_child.stdout.take().unwrap();
        let cli_err = cli_child.stderr.take().unwrap();
        guard.cli = Some(cli_child);

        let cli_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        for r in [Box::new(cli_out) as Box<dyn Read + Send>, Box::new(cli_err)] {
            let lines = cli_lines.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(r).lines().map_while(Result::ok) {
                    if line.contains("Environment:")
                        || line.contains("Connecting to")
                        || line.contains("Failed")
                        || line.contains("Invalid")
                        || line.contains("401")
                    {
                        println!("CLI: {line}");
                    }
                    lines.lock().unwrap().push(line);
                }
            });
        }

        let t1 = std::time::Instant::now();
        let mut joined = false;
        while t1.elapsed() < Duration::from_secs(40) {
            if srv_lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("OfflineFriend joined the game"))
            {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }

        let srv_dump = srv_lines.lock().unwrap().join("\n");
        let cli_dump = cli_lines.lock().unwrap().join("\n");
        assert!(joined, "offline client did not join online-mode=true server!\nCLI:\n{cli_dump}\nSRV:\n{srv_dump}");
        assert!(!cli_dump.contains("Failed to verify authentication"), "401/auth fail remained in client log:\n{cli_dump}");
        assert!(!cli_dump.contains("Invalid session"), "Invalid session appeared:\n{cli_dump}");
        assert!(!srv_dump.contains("Failed to verify username"), "Failed to verify username appeared:\n{srv_dump}");
    }
}
