//! One saved proxy for app-owned outbound connections.
use reqwest::{Client, ClientBuilder, NoProxy, Proxy, Url};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Mutex;

const LOOPBACK_BYPASS: &str = "localhost,127.0.0.0/8,::1,0.0.0.0";

pub(super) fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") || host == "0.0.0.0" {
        return true;
    }
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| {
            #[cfg(target_os = "android")]
            return Some(PathBuf::from("/data/user/0/app.solomd/files"));
            #[cfg(not(target_os = "android"))]
            None
        })
}

fn path() -> Option<PathBuf> {
    Some(user_home_dir()?.join(".solomd").join("proxy"))
}

pub(crate) fn read() -> Result<Option<String>, String> {
    let Some(path) = path() else { return Ok(None) };
    match fs::read_to_string(path) {
        Ok(raw) => Ok((!raw.trim().is_empty()).then(|| raw.trim().to_owned())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot read the SoloMD proxy setting: {e}")),
    }
}

fn parse(raw: &str) -> Result<Url, String> {
    let invalid = || {
        "Invalid proxy URL. Use http://, https://, socks5:// or socks5h:// followed by a host and port.".to_string()
    };
    if raw.chars().any(char::is_control) {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
        || url.host().is_none()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Proxy::all(url.clone()).map_err(|_| invalid())?;
    Ok(url)
}

#[tauri::command]
pub fn proxy_get() -> Result<String, String> {
    Ok(read()?.unwrap_or_default())
}

#[tauri::command]
pub fn proxy_set(url: String) -> Result<(), String> {
    let path = path().ok_or("No home directory for the proxy setting")?;
    let url = url.trim();
    if url.is_empty() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Cannot clear the SoloMD proxy setting: {e}")),
        };
    }
    parse(url)?;
    fs::create_dir_all(path.parent().expect("proxy has parent")).map_err(|e| e.to_string())?;
    // Keep concurrent readers from seeing a partial proxy URL. Restrict the
    // file on Unix because the URL can contain credentials.
    let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("proxy has parent"))
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut file, url.as_bytes()).map_err(|e| e.to_string())?;
    file.persist(path).map_err(|e| e.error.to_string())?;
    Ok(())
}

pub(crate) fn apply(builder: ClientBuilder, saved: &str) -> Result<ClientBuilder, String> {
    let proxy = Proxy::all(parse(saved)?).map_err(|_| "Invalid SoloMD proxy URL")?;
    Ok(builder
        .no_proxy()
        .proxy(proxy.no_proxy(NoProxy::from_string(LOOPBACK_BYPASS))))
}

pub(crate) fn build(builder: ClientBuilder) -> Result<Client, String> {
    build_with(builder, read()?.as_deref())
}

pub(super) fn build_with(builder: ClientBuilder, saved: Option<&str>) -> Result<Client, String> {
    let builder = match saved {
        Some(saved) => apply(builder, saved)?,
        None => builder,
    };
    builder
        .build()
        .map_err(|_| "Could not initialize the HTTP client".into())
}

/// Replace a pooled client when the setting changes (including clearing it).
#[derive(Default)]
pub(crate) struct ClientCache(Mutex<Option<(Option<String>, Client)>>);

impl ClientCache {
    pub(crate) fn get(&self, builder: impl FnOnce() -> ClientBuilder) -> Result<Client, String> {
        let saved = read()?;
        let mut cache = self.0.lock().map_err(|_| "HTTP client cache unavailable")?;
        if let Some((last, client)) = cache.as_ref() {
            if last == &saved {
                return Ok(client.clone());
            }
        }
        let client = build_with(builder(), saved.as_deref())?;
        *cache = Some((saved, client.clone()));
        Ok(client)
    }
}

// WebView's native proxy is set at creation, not per request. Keep a
// process-wide snapshot so new WebView2 windows use the same environment.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn webview_proxy() -> Option<Url> {
    static STARTUP_PROXY: std::sync::OnceLock<Option<Url>> = std::sync::OnceLock::new();
    STARTUP_PROXY
        .get_or_init(|| match read() {
            Ok(None) => None,
            Ok(Some(raw)) => Some(
                parse(&raw)
                    .ok()
                    .and_then(|url| webview_endpoint(&url))
                    .unwrap_or_else(|| Url::parse("http://127.0.0.1:1").expect("static URL")),
            ),
            // Never silently route WebView resources direct on malformed settings.
            Err(_) => Some(Url::parse("http://127.0.0.1:1").expect("static URL")),
        })
        .clone()
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn webview_endpoint(url: &Url) -> Option<Url> {
    // Wry accepts the socks5 spelling. Both Chromium and GIO's SOCKS5
    // transport pass hostnames to the proxy when given a hostname.
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let (scheme, default_port) = match url.scheme() {
        "http" => ("http", 80),
        "socks5" | "socks5h" => ("socks5", 1080),
        #[cfg(target_os = "windows")]
        "https" => ("https", 443),
        _ => return None,
    };
    Url::parse(&format!(
        "{scheme}://{}:{}",
        url.host()?,
        url.port().unwrap_or(default_port)
    ))
    .ok()
}

#[cfg(target_os = "windows")]
pub(crate) fn init_webview_proxy() {
    if let Some(endpoint) = webview_proxy() {
        // Set before Tauri creates any WebView. This applies to all editor,
        // slideshow and capture windows, including ones created from JS.
        let host = endpoint.host().expect("validated endpoint host");
        let port = endpoint
            .port_or_known_default()
            .expect("validated endpoint port");
        let mut args = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").unwrap_or_default();
        args.push_str(&format!(" --proxy-server={0}://{host}:{port} --proxy-bypass-list=localhost;*.localhost;127.0.0.0/8;[::1];0.0.0.0 --force-webrtc-ip-handling-policy=disable_non_proxied_udp", endpoint.scheme()));
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", args);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn configure_webview<R: tauri::Runtime>(context: &mut tauri::Context<R>) {
    if let Some(proxy) = webview_proxy() {
        for window in &mut context.config_mut().app.windows {
            window.proxy_url = Some(proxy.clone());
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn webview_proxy_snapshot() -> Option<Url> {
    webview_proxy()
}

#[tauri::command]
pub fn proxy_window_url() -> Option<String> {
    #[cfg(target_os = "linux")]
    return webview_proxy().map(|url| url.to_string());
    #[cfg(not(target_os = "linux"))]
    None
}

#[tauri::command]
pub fn proxy_configured() -> Result<bool, String> {
    Ok(read()?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn builder() -> ClientBuilder {
        Client::builder()
            .timeout(Duration::from_secs(3))
            .tls_built_in_root_certs(false)
    }

    #[test]
    fn rejects_bad_proxy_settings_without_echoing_credentials() {
        for input in [
            "https://secret:pass@host/path",
            "file:///tmp/proxy",
            "http://",
            "blah",
        ] {
            let err = parse(input).unwrap_err();
            assert!(!err.contains("secret"));
        }
        assert!(parse("socks5h://127.0.0.1:1080").is_ok());
        assert!(parse("http://127.0.0.1:80").is_ok());
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn desktop_webview_accepts_saved_socks5h() {
        let url = parse("socks5h://127.0.0.1:1080").unwrap();
        assert_eq!(
            webview_endpoint(&url).unwrap().as_str(),
            "socks5://127.0.0.1:1080"
        );
    }

    #[tokio::test]
    async fn explicit_http_proxy_intercepts_external_requests() {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = proxy.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET http://external.invalid/latest HTTP/1.1\r\n"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        let client = build_with(builder(), Some(&proxy_url)).unwrap();
        assert_eq!(
            client
                .get("http://external.invalid/latest")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ok"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5h_passes_dns_to_the_proxy() {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("socks5h://{}", proxy.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = proxy.accept().await.unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 5);
            let methods = socket.read_u8().await.unwrap();
            let mut offered = vec![0; methods as usize];
            socket.read_exact(&mut offered).await.unwrap();
            assert!(offered.contains(&0));
            socket.write_all(&[5, 0]).await.unwrap();
            let mut head = [0; 4];
            socket.read_exact(&mut head).await.unwrap();
            assert_eq!(head, [5, 1, 0, 3]);
            let len = socket.read_u8().await.unwrap();
            let mut host = vec![0; len as usize];
            socket.read_exact(&mut host).await.unwrap();
            assert_eq!(host, b"external.invalid");
            assert_eq!(socket.read_u16().await.unwrap(), 80);
            socket
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET /models HTTP/1.1\r\n"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        let client = build_with(builder(), Some(&url)).unwrap();
        assert_eq!(
            client
                .get("http://external.invalid/models")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ok"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refused_proxy_does_not_retry_direct() {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", proxy.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = proxy.accept().await.unwrap();
            drop(socket);
        });
        let client = build_with(builder(), Some(&url)).unwrap();
        assert!(client
            .get("http://external.invalid/never-direct")
            .send()
            .await
            .is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_is_direct_even_with_an_unreachable_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET /api/tags HTTP/1.1\r\n"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        let client = build_with(builder(), Some("socks5h://127.0.0.1:1")).unwrap();
        assert_eq!(
            client
                .get(format!("http://{addr}/api/tags"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "ok"
        );
        server.await.unwrap();
    }
}
