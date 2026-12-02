use std::time::Duration;

use crate::error::InertiaError;
use crate::{InertiaPage, InertiaSSRPage};

thread_local! {
    /// Client for the SSR server, built once per thread so renders share a connection pool
    /// instead of opening a new TCP connection each time. It is per thread rather than global
    /// because pooled connections belong to the runtime that opened them, and actix-web runs
    /// one runtime per worker thread.
    static SSR_CLIENT: reqwest::Client = reqwest::Client::new();
}

pub(crate) async fn request_page_render(
    server_url: &reqwest::Url,
    page: &InertiaPage<'_>,
) -> Result<InertiaSSRPage, InertiaError> {
    let mut render_endpoint = server_url.clone();
    render_endpoint.set_path("render");

    let client = SSR_CLIENT.with(reqwest::Client::clone);

    let response = client
        .get(render_endpoint)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&page)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|err| {
            InertiaError::SsrError(format!(
                "Failed to render the page at the SSR Server: {}",
                err
            ))
        })?;

    let body = response
        .bytes()
        .await
        .map_err(|err| {
            InertiaError::SsrError(format!("Failed to read SSR response's bytes: {err}"))
        })?
        .to_vec();

    serde_json::from_slice::<InertiaSSRPage>(&body).map_err(|json_err| {
        let body_as_text = String::from_utf8(body);
        match body_as_text {
            Ok(text_body) => InertiaError::SsrError(format!(
                "Failed to deserialize InertiaSSRPage object \
                from body with error: {json_err}. Received body: {text_body}"
            )),
            Err(text_error) => InertiaError::SsrError(format!(
                "Failed to deserialize InertiaSSRPage object \
                from body with error: {json_err}. Also failed to read bytes as text \
                with error: {text_error}",
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    const RENDERED: &str = r#"{"head":["<title>ok</title>"],"body":"<h1>ok</h1>"}"#;

    /// A loopback stand-in for the Node SSR server: it answers every request on a
    /// connection with `RENDERED`, keeps connections alive, and counts how many it accepted.
    fn spawn_ssr_server() -> (reqwest::Url, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || serve_connection(stream));
            }
        });
        (url, accepted)
    }

    fn serve_connection(stream: std::net::TcpStream) {
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        loop {
            let mut content_length = 0;
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                RENDERED.len(),
                RENDERED
            );
            writer.write_all(response.as_bytes()).unwrap();
        }
    }

    fn page() -> InertiaPage<'static> {
        InertiaPage::new(
            "Home".into(),
            "/",
            None,
            serde_json::Map::new(),
            None,
            None,
            false,
            false,
        )
    }

    #[tokio::test]
    async fn consecutive_renders_reuse_one_connection_to_the_ssr_server() {
        let (url, accepted) = spawn_ssr_server();
        let page = page();

        for _ in 0..3 {
            let rendered = request_page_render(&url, &page).await.unwrap();
            assert_eq!(rendered.get_body(), "<h1>ok</h1>");
        }

        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }
}

/// The root element sent when there is no server-rendered body: the page object as JSON in the
/// `data-page` attribute, which the client reads to render the page itself.
///
/// The JSON is escaped for an HTML attribute. Page data holds the request's URL, props that echo
/// what the visitor sent and arbitrary content; written raw, the first apostrophe in it would end
/// the attribute, the client could no longer parse the page, and whatever followed would be
/// parsed as markup.
#[cfg(any(
    feature = "vite-template-resolver",
    feature = "vite-hbs-template-resolver"
))]
pub(crate) fn page_container(page: &InertiaPage<'_>) -> Result<String, InertiaError> {
    let json = serde_json::to_string(page).map_err(|_| {
        InertiaError::SerializationError(format!("Failed to serialize view_data.page: {:?}", page))
    })?;

    Ok(format!(
        "<div id='app' data-page='{}'></div>\n",
        escape_attribute(&json)
    ))
}

/// Escapes `value` for use inside a quoted HTML attribute, whichever quote delimits it.
#[cfg(any(
    feature = "vite-template-resolver",
    feature = "vite-hbs-template-resolver"
))]
fn escape_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + value.len() / 4);
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}
