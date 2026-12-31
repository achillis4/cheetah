//! Serves a folder to the browser on this computer, and tells its pages to reload when a file they
//! were served changes.

use std::{
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{FutureExt, StreamExt as _, select_biased, stream::FuturesUnordered};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use smol::{
    Timer,
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

const MAX_REQUEST_BYTES: usize = 32 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_millis(300);
/// Checks between two messages that only find out whether the page is still open.
const CHECKS_PER_PING: usize = 30;
const INTERNAL_PREFIX: &str = "/__cheetah_preview/";
const EVENTS_PATH: &str = "/__cheetah_preview/events";
const RELOAD_SCRIPT: &str = "<script>new EventSource(\"/__cheetah_preview/events\").onmessage = () => location.reload()</script>";
const ESCAPED_IN_PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'\\')
    .add(b'`')
    .add(b'{')
    .add(b'}');

pub(crate) struct PreviewServer {
    shared: Arc<Shared>,
}

struct Shared {
    root: PathBuf,
    address: SocketAddr,
    /// Known only to pages opened from the app. Without it, other users of this computer and other
    /// websites in the browser could read the folder.
    token: String,
    /// The files that pages asked for, as they were at that time
    served: Mutex<HashMap<PathBuf, Option<FileStamp>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    size: u64,
}

struct Request {
    is_head: bool,
    path: String,
    host: String,
    cookies: String,
    range: Option<String>,
}

impl PreviewServer {
    /// Returns the server and the future that has to be polled for it to answer. `root` has to be
    /// a canonical path.
    pub(crate) async fn bind(root: PathBuf) -> Result<(Self, impl Future<Output = ()> + Send)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let shared = Arc::new(Shared {
            root,
            address: listener.local_addr()?,
            token: Uuid::new_v4().simple().to_string(),
            served: Mutex::default(),
        });
        let serve = serve(listener, shared.clone());
        Ok((Self { shared }, serve))
    }

    /// The address that opens `file`, which has to be a canonical path. `None` if it is outside of
    /// the folder.
    pub(crate) fn url_for(&self, file: &Path) -> Option<PageUrl> {
        let relative = file.strip_prefix(&self.shared.root).ok()?;
        let path = relative
            .components()
            .map(|component| {
                utf8_percent_encode(component.as_os_str().to_str()?, ESCAPED_IN_PATH)
                    .to_string()
                    .into()
            })
            .collect::<Option<Vec<String>>>()?
            .join("/");
        let Shared { address, token, .. } = &*self.shared;
        Some(PageUrl {
            open: format!("http://{address}{INTERNAL_PREFIX}open/{token}/{path}"),
            shown: format!("http://{address}/{path}"),
        })
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct PageUrl {
    /// Gives the browser access and leads to the page.
    pub(crate) open: String,
    pub(crate) shown: String,
}

#[expect(
    clippy::disallowed_methods,
    reason = "The server answers real connections, which the timers of GPUI's tests do not know."
)]
async fn wait(duration: Duration) {
    Timer::after(duration).await;
}

async fn serve(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = FuturesUnordered::new();
    loop {
        select_biased! {
            result = connections.select_next_some() => {
                if let Err(error) = result {
                    log::debug!("HTML preview connection ended: {error:#}");
                }
            }
            accepted = listener.accept().fuse() => match accepted {
                Ok((stream, _)) => connections.push(answer(stream, shared.clone())),
                Err(error) => {
                    log::warn!("HTML preview could not accept a connection: {error}");
                    wait(CHECK_INTERVAL).await;
                }
            },
        }
    }
}

async fn answer(mut stream: TcpStream, shared: Arc<Shared>) -> Result<()> {
    let request = select_biased! {
        request = read_request(&mut stream).fuse() => request?,
        _ = FutureExt::fuse(wait(REQUEST_TIMEOUT)) => anyhow::bail!("no request arrived"),
    };
    let Some(request) = request else {
        return respond(&mut stream, "400 Bad Request", &[], b"Bad request", false).await;
    };

    // Another website can point its own name at this address, but the browser then sends that name.
    let is_our_host = request.host == shared.address.to_string();
    if !is_our_host {
        return respond(
            &mut stream,
            "403 Forbidden",
            &[],
            b"Forbidden",
            request.is_head,
        )
        .await;
    }

    let cookie = format!("cheetah_preview_{}={}", shared.address.port(), shared.token);
    if let Some(rest) = request
        .path
        .strip_prefix(INTERNAL_PREFIX)
        .and_then(|path| path.strip_prefix("open/"))
        && let Some(path) = rest
            .strip_prefix(shared.token.as_str())
            .filter(|path| path.starts_with('/'))
    {
        let headers = [
            ("Location", path.to_string()),
            (
                "Set-Cookie",
                format!("{cookie}; Path=/; HttpOnly; SameSite=Strict"),
            ),
        ];
        return respond(&mut stream, "302 Found", &headers, b"", request.is_head).await;
    }
    if !request
        .cookies
        .split(';')
        .any(|candidate| candidate.trim() == cookie)
    {
        let message = b"Open this page from Cheetah.";
        return respond(&mut stream, "403 Forbidden", &[], message, request.is_head).await;
    }
    if request.path == EVENTS_PATH {
        return send_changes(stream, &shared).await;
    }
    send_file(&mut stream, &shared, &request).await
}

async fn read_request(stream: &mut TcpStream) -> Result<Option<Request>> {
    let mut received = Vec::new();
    let mut chunk = [0; 4096];
    while !received.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream.read(&mut chunk).await?;
        anyhow::ensure!(count > 0, "the browser closed the connection");
        received.extend_from_slice(chunk.get(..count).unwrap_or_default());
        if received.len() > MAX_REQUEST_BYTES {
            return Ok(None);
        }
    }
    Ok(parse_request(&String::from_utf8_lossy(&received)))
}

fn parse_request(text: &str) -> Option<Request> {
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let is_head = match request_line.next()? {
        "GET" => false,
        "HEAD" => true,
        _ => return None,
    };
    let target = request_line.next()?;
    if !target.starts_with('/') {
        return None;
    }
    let mut request = Request {
        is_head,
        path: target.split(['?', '#']).next()?.to_string(),
        host: String::new(),
        cookies: String::new(),
        range: None,
    };
    for line in lines.take_while(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => request.host = value.to_string(),
            "cookie" => request.cookies = value.to_string(),
            "range" => request.range = Some(value.to_string()),
            _ => {}
        }
    }
    Some(request)
}

async fn respond(
    stream: &mut TcpStream,
    status: &str,
    headers: &[(&str, String)],
    body: &[u8],
    is_head: bool,
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !is_head {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

pub(crate) fn is_hidden(relative_path: &Path) -> bool {
    relative_path.components().any(|component| {
        matches!(component, Component::Normal(name) if name.as_encoded_bytes().starts_with(b"."))
    })
}

/// The path in the folder that an address stands for, unless it would leave the folder.
fn requested_path(root: &Path, url_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode_str(url_path).decode_utf8().ok()?;
    let relative = Path::new(decoded.trim_start_matches('/'));
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
        // The page's scripts can read what is served, and hidden files often hold secrets.
        .then_some(relative)
        .filter(|relative| !is_hidden(relative))
        .map(|relative| root.join(relative))
}

async fn send_file(stream: &mut TcpStream, shared: &Shared, request: &Request) -> Result<()> {
    let is_head = request.is_head;
    let not_found = b"Not found";
    let Some(mut path) = requested_path(&shared.root, &request.path) else {
        return respond(stream, "404 Not Found", &[], not_found, is_head).await;
    };
    let is_directory = smol::fs::metadata(&path)
        .await
        .is_ok_and(|metadata| metadata.is_dir());
    if is_directory {
        if !request.path.ends_with('/') {
            // Two leading slashes would be the address of another website.
            let path = request.path.trim_start_matches('/');
            let headers = [("Location", format!("/{path}/"))];
            return respond(stream, "302 Found", &headers, b"", is_head).await;
        }
        path.push("index.html");
    }

    // Before reading, so that a change in between is noticed. Missing files count as well, because
    // the page needs them once they exist.
    let stamp = file_stamp(&path).await;
    shared
        .served
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(path.clone(), stamp);

    // A link inside the folder can lead out of it.
    let is_inside = smol::fs::canonicalize(&path)
        .await
        .is_ok_and(|path| path.starts_with(&shared.root));
    let contents = if is_inside {
        smol::fs::read(&path).await.ok()
    } else {
        None
    };
    let Some(mut contents) = contents else {
        return respond(stream, "404 Not Found", &[], not_found, is_head).await;
    };

    let content_type = content_type(&path);
    let mut headers = vec![("Content-Type", content_type.to_string())];
    if content_type.starts_with("text/html") {
        insert_reload_script(&mut contents);
        return respond(stream, "200 OK", &headers, &contents, is_head).await;
    }
    headers.push(("Accept-Ranges", "bytes".to_string()));
    // Safari only plays media from servers that can send parts of a file.
    if let Some(range) = request
        .range
        .as_deref()
        .and_then(|range| parse_range(range, contents.len()))
    {
        headers.push((
            "Content-Range",
            format!(
                "bytes {}-{}/{}",
                range.start,
                range.end.saturating_sub(1),
                contents.len()
            ),
        ));
        let part = contents.get(range).context("range outside of the file")?;
        return respond(stream, "206 Partial Content", &headers, part, is_head).await;
    }
    respond(stream, "200 OK", &headers, &contents, is_head).await
}

fn parse_range(header: &str, length: usize) -> Option<Range<usize>> {
    let (start, end) = header.strip_prefix("bytes=")?.split_once('-')?;
    let range = if start.is_empty() {
        length.saturating_sub(end.parse().ok()?)..length
    } else {
        let end = if end.is_empty() {
            length
        } else {
            end.parse::<usize>().ok()?.saturating_add(1).min(length)
        };
        start.parse().ok()?..end
    };
    (range.start < range.end).then_some(range)
}

fn insert_reload_script(page: &mut Vec<u8>) {
    let closing_tag = b"</body";
    let position = page
        .windows(closing_tag.len())
        .rposition(|window| window.eq_ignore_ascii_case(closing_tag))
        .unwrap_or(page.len());
    page.splice(position..position, RELOAD_SCRIPT.bytes());
}

async fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = smol::fs::metadata(path).await.ok()?;
    Some(FileStamp {
        modified: metadata.modified().ok(),
        size: metadata.len(),
    })
}

async fn send_changes(mut stream: TcpStream, shared: &Shared) -> Result<()> {
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        )
        .await?;
    // Each page compares with what it was served itself, since another one may have reloaded.
    let mut known = HashMap::default();
    let mut checks = 0;
    loop {
        {
            let served = shared.served.lock().unwrap_or_else(PoisonError::into_inner);
            for (path, stamp) in &*served {
                known.entry(path.clone()).or_insert(*stamp);
            }
        }
        let mut has_changed = false;
        for (path, known_stamp) in &mut known {
            // Editors may replace a file by deleting it first, so wait until it is back.
            if let Some(stamp) = file_stamp(path).await
                && *known_stamp != Some(stamp)
            {
                *known_stamp = Some(stamp);
                has_changed = true;
            }
        }
        checks += 1;
        if has_changed {
            stream.write_all(b"data: reload\n\n").await?;
            stream.flush().await?;
        } else if checks % CHECKS_PER_PING == 0 {
            stream.write_all(b":\n\n").await?;
            stream.flush().await?;
        }
        wait(CHECK_INTERVAL).await;
    }
}

fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestServer {
        server: PreviewServer,
        directory: tempfile::TempDir,
        _serve: smol::Task<()>,
    }

    impl TestServer {
        async fn start(files: &[(&str, &str)]) -> Self {
            let directory = tempfile::tempdir().expect("temporary folder");
            for (name, contents) in files {
                let path = directory.path().join(name);
                std::fs::create_dir_all(path.parent().expect("a file is in a folder"))
                    .expect("create folder");
                std::fs::write(path, contents).expect("write file");
            }
            let root = directory.path().canonicalize().expect("folder exists");
            let (server, serve) = PreviewServer::bind(root).await.expect("bind");
            Self {
                server,
                directory,
                _serve: smol::spawn(serve),
            }
        }

        async fn send(&self, path: &str, headers: &str) -> TcpStream {
            let address = self.server.shared.address;
            let mut stream = TcpStream::connect(address).await.expect("connect");
            let host = if headers.contains("Host:") {
                String::new()
            } else {
                format!("Host: {address}\r\n")
            };
            stream
                .write_all(format!("GET {path} HTTP/1.1\r\n{host}{headers}\r\n").as_bytes())
                .await
                .expect("send request");
            stream
        }

        async fn get(&self, path: &str, headers: &str) -> String {
            let mut response = String::new();
            self.send(path, headers)
                .await
                .read_to_string(&mut response)
                .await
                .expect("read response");
            response
        }

        fn cookie(&self) -> String {
            let Shared { address, token, .. } = &*self.server.shared;
            format!(
                "Cookie: other=1; cheetah_preview_{}={token}\r\n",
                address.port()
            )
        }
    }

    fn block_on<T>(test: impl Future<Output = T>) -> T {
        smol::block_on(async {
            select_biased! {
                result = std::pin::pin!(test.fuse()) => result,
                _ = FutureExt::fuse(wait(Duration::from_secs(20))) => panic!("timed out"),
            }
        })
    }

    #[test]
    fn opens_a_page_and_serves_its_files() {
        block_on(async {
            let test = TestServer::start(&[
                ("site/my page.html", "<body>hello</BODY>"),
                ("style.css", "a {}"),
                ("docs/index.html", "docs"),
            ])
            .await;
            let root = test.server.shared.root.clone();
            let url = test
                .server
                .url_for(&root.join("site/my page.html"))
                .expect("the page is in the folder");
            assert_eq!(
                url.shown,
                format!("http://{}/site/my%20page.html", test.server.shared.address)
            );
            let path = url
                .open
                .strip_prefix(&format!("http://{}", test.server.shared.address))
                .expect("the address is local");
            let redirect = test.get(path, "").await;
            assert!(redirect.contains("Location: /site/my%20page.html\r\n"));
            assert!(redirect.contains("HttpOnly; SameSite=Strict"));

            let cookie = test.cookie();
            let page = test.get("/site/my%20page.html?a=1", &cookie).await;
            assert!(page.starts_with("HTTP/1.1 200 OK"));
            assert!(page.ends_with(&format!("<body>hello{RELOAD_SCRIPT}</BODY>")));

            let style = test.get("/style.css", &cookie).await;
            assert!(style.contains("Content-Type: text/css"));
            assert!(style.ends_with("\r\n\r\na {}"));

            let part = test
                .get("/style.css", &format!("{cookie}Range: bytes=2-\r\n"))
                .await;
            assert!(part.starts_with("HTTP/1.1 206"));
            assert!(part.contains("Content-Range: bytes 2-3/4"));
            assert!(part.ends_with("\r\n\r\n{}"));

            assert!(
                test.get("/docs", &cookie)
                    .await
                    .contains("Location: /docs/\r\n")
            );
            assert!(test.get("/docs/", &cookie).await.contains("\r\n\r\ndocs"));
            assert_eq!(test.server.url_for(Path::new("/elsewhere.html")), None);
        });
    }

    #[test]
    fn refuses_other_visitors_and_other_folders() {
        block_on(async {
            let test = TestServer::start(&[
                ("a.html", "secret"),
                (".env", "secret"),
                (".git/config", "secret"),
            ])
            .await;
            let cookie = test.cookie();
            for (path, headers) in [
                ("/a.html", String::new()),
                ("/a.html", "Cookie: cheetah_preview_1=x\r\n".to_string()),
                ("/a.html", format!("Host: evil.example\r\n{cookie}")),
                ("/__cheetah_preview/open/wrong/a.html", String::new()),
                (EVENTS_PATH, String::new()),
            ] {
                let response = test.get(path, &headers).await;
                assert!(response.starts_with("HTTP/1.1 403"), "{path}: {response}");
            }
            for path in [
                "/../a.html",
                "/%2e%2e/a.html",
                "/..%2Fa.html",
                "/missing.html",
                "/.env",
                "/%2eenv",
                "/.git/config",
            ] {
                let response = test.get(path, &cookie).await;
                assert!(response.starts_with("HTTP/1.1 404"), "{path}: {response}");
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn links_out_of_the_folder_are_not_followed() {
        block_on(async {
            let test = TestServer::start(&[("a.html", "a")]).await;
            let outside = tempfile::tempdir().expect("temporary folder");
            std::fs::write(outside.path().join("secret.txt"), "secret").expect("write file");
            std::os::unix::fs::symlink(
                outside.path().join("secret.txt"),
                test.directory.path().join("link.txt"),
            )
            .expect("create link");
            let response = test.get("/link.txt", &test.cookie()).await;
            assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        });
    }

    #[test]
    fn pages_reload_when_a_file_they_use_changes() {
        block_on(async {
            let test = TestServer::start(&[
                ("a.html", "a"),
                ("style.css", "a {}"),
                ("unused.css", "a {}"),
            ])
            .await;
            let cookie = test.cookie();
            for path in ["/a.html", "/style.css", "/late.js"] {
                test.get(path, &cookie).await;
            }
            let mut events = test.send(EVENTS_PATH, &cookie).await;
            let mut buffer = [0; 1024];
            let count = events.read(&mut buffer).await.expect("read headers");
            assert!(String::from_utf8_lossy(&buffer[..count]).contains("text/event-stream"));

            let write = |name: &str, contents: &str| {
                std::fs::write(test.directory.path().join(name), contents).expect("write file")
            };
            write("unused.css", "b { color: red }");
            let unrelated = select_biased! {
                _ = events.read(&mut buffer).fuse() => true,
                _ = FutureExt::fuse(wait(CHECK_INTERVAL * 3)) => false,
            };
            assert!(!unrelated, "a file that no page uses should not reload it");

            for (name, contents) in [("style.css", "b { color: red }"), ("late.js", "run()")] {
                write(name, contents);
                let count = events.read(&mut buffer).await.expect("read event");
                assert_eq!(&buffer[..count], b"data: reload\n\n", "{name}");
            }
        });
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range("bytes=0-1", 10), Some(0..2));
        assert_eq!(parse_range("bytes=4-", 10), Some(4..10));
        assert_eq!(parse_range("bytes=-3", 10), Some(7..10));
        assert_eq!(parse_range("bytes=0-99", 10), Some(0..10));
        for invalid in [
            "bytes=10-",
            "bytes=5-2",
            "bytes=a-b",
            "items=0-1",
            "bytes=-",
        ] {
            assert_eq!(parse_range(invalid, 10), None, "{invalid}");
        }
    }
}
