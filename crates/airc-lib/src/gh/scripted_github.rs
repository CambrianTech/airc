//! A scripted GitHub for the HTTP client's wire tests (card 73e67eb6: shared by airc-lib's own
//! client tests and airc-cli's merger-gate tests, so it lives once beside the client). Test and
//! `mock` builds only; production never links it.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Scripted local HTTP listener: accepts ONE connection per
/// scripted (status, body) response, captures each raw request
/// (head + body, honouring Content-Length), replies, closes.
/// Returns (base_url, join-handle-yielding-captured-requests).
/// The listener drops after the last scripted response, so any
/// extra request (a retry storm) fails to connect — loud in the
/// caller's error, and visible as `captured.len()` to asserts.
pub async fn scripted_server<B: Into<String>>(
    responses: Vec<(u16, B)>,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    serve(
        responses
            .into_iter()
            .map(|(status, body)| (status, String::new(), body.into()))
            .collect(),
    )
    .await
}

/// One scripted response that also carries `headers` (`name: value\r\n` lines), such as
/// GitHub's rate-limit headers.
pub async fn scripted_server_with_headers(
    status: u16,
    headers: &str,
    body: &str,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    serve(vec![(status, headers.to_string(), body.to_string())]).await
}

async fn serve(
    responses: Vec<(u16, String, String)>,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local listener");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let mut captured = Vec::new();
        for (status, headers, body) in responses {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read headers, then Content-Length more bytes (POST/PUT
            // bodies); GETs have no body and stop at the blank line.
            let request = loop {
                let n = stream.read(&mut chunk).await.expect("read request");
                if n == 0 {
                    break String::from_utf8_lossy(&buf).to_string();
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(headers_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..headers_end]).to_lowercase();
                    let content_length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= headers_end + 4 + content_length {
                        break String::from_utf8_lossy(&buf).to_string();
                    }
                }
            };
            captured.push(request);
            let reason = if status < 400 { "OK" } else { "NOPE" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\n{headers}\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            stream.flush().await.expect("flush");
        }
        captured
    });
    (format!("http://{addr}"), handle)
}

/// Await the scripted server with a deadline so a client that makes
/// FEWER requests than scripted hangs the test loudly instead of
/// forever.
pub async fn join_server(handle: tokio::task::JoinHandle<Vec<String>>) -> Vec<String> {
    tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("server saw fewer requests than scripted (client gave up early?)")
        .expect("server task panicked")
}
