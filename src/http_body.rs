//! Reads the answers of HTTP servers, none of which is trusted to end its body.

/// Why a body was not read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BodyError {
    #[error("the response exceeds {0} bytes")]
    TooLarge(usize),
    #[error(transparent)]
    Read(#[from] reqwest::Error),
}

/// The body of `response`, of at most `max_bytes`. A longer one is an error as soon as its
/// announced length or the bytes read show it, so no more than that is ever held.
pub(crate) async fn read_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(BodyError::TooLarge(max_bytes));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > max_bytes - body.len() {
            return Err(BodyError::TooLarge(max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::future::Future;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// A local server that answers every request with `status` and a body, and its URL.
    async fn serve(status: u16, body: Option<String>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        if stream.read_buf(&mut request).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let head = format!("HTTP/1.1 {status} X\r\nconnection: close\r\n");
                    let Some(body) = body else {
                        let _ = stream.write_all(format!("{head}\r\n").as_bytes()).await;
                        // Slow enough not to fill the memory of a reader without a limit.
                        while stream.write_all(&[b' '; 64 * 1024]).await.is_ok() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        return;
                    };
                    let head = format!("{head}content-length: {}\r\n\r\n", body.len());
                    let _ = stream.write_all((head + &body).as_bytes()).await;
                });
            }
        });
        url
    }

    /// The URL of a server that answers with `body`.
    pub(crate) async fn server(body: &str) -> String {
        serve(200, Some(body.to_string())).await
    }

    /// The URL of a server whose body never ends.
    pub(crate) async fn endless_server(status: u16) -> String {
        serve(status, None).await
    }

    /// The result of a read from [`endless_server`], which has to end well before the time limit
    /// of any request.
    pub(crate) async fn ends_early<T>(read: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("still reading an endless body")
    }

    #[tokio::test]
    async fn reads_a_body_up_to_its_limit() {
        let url = server("12345678").await;
        assert_eq!(
            read_body(reqwest::get(&url).await.unwrap(), 8)
                .await
                .unwrap(),
            b"12345678"
        );
        let over = read_body(reqwest::get(&url).await.unwrap(), 7).await;
        assert!(matches!(over, Err(BodyError::TooLarge(7))), "{over:?}");

        let url = endless_server(200).await;
        let endless = ends_early(read_body(reqwest::get(&url).await.unwrap(), 100_000)).await;
        assert!(
            matches!(endless, Err(BodyError::TooLarge(100_000))),
            "{endless:?}"
        );
    }
}
