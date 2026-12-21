//! GPUI's HTTP client: GitHub pull requests, avatar images (`img(url)`) and
//! the update download. Official GPUI defines the `HttpClient` interface but
//! publishes no implementation, so this one sends through reqwest. reqwest
//! needs a Tokio runtime, which GPUI's executors are not: requests are sent on
//! a one-thread runtime of this module's own.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context as _;
use futures::future::{BoxFuture, Either};
use futures::{AsyncReadExt as _, FutureExt as _, TryStreamExt as _};
use http_client::{AsyncBody, HttpClient, Inner, RedirectPolicy, RequestTimeout, Url, http};
use reqwest::header::HeaderValue;

pub struct ReqwestClient {
    /// Follows redirects, up to reqwest's default of ten, whatever limit the
    /// request names (`FollowLimit`, `FollowAll`): only the image loader and
    /// the update download ask to follow them, and theirs go once or twice.
    client: reqwest::Client,
    /// For a request that asks not to follow them: reqwest sets the policy
    /// per client, not per request.
    no_redirects: reqwest::Client,
    user_agent: HeaderValue,
}

impl ReqwestClient {
    /// A client that names itself `user_agent` on every request.
    pub fn new(user_agent: &str) -> anyhow::Result<Arc<Self>> {
        let user_agent = HeaderValue::from_str(user_agent)?;
        let builder = || {
            reqwest::Client::builder()
                .use_rustls_tls()
                .user_agent(user_agent.clone())
                .connect_timeout(Duration::from_secs(10))
                // Drop connections that silently went bad (NAT timeouts)
                // instead of reusing them.
                .tcp_keepalive(Duration::from_secs(30))
                .pool_idle_timeout(Duration::from_secs(30))
        };
        Ok(Arc::new(Self {
            client: builder().build()?,
            no_redirects: builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            user_agent,
        }))
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("randori-http")
            .enable_all()
            .build()
            .expect("starting the HTTP runtime")
    })
}

impl HttpClient for ReqwestClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        req: http::Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<http::Response<AsyncBody>>> {
        let (parts, body) = req.into_parts();
        let client = match parts.extensions.get::<RedirectPolicy>() {
            Some(RedirectPolicy::NoFollow) => &self.no_redirects,
            _ => &self.client,
        };
        let mut request = client
            .request(parts.method, parts.uri.to_string())
            .headers(parts.headers);
        if let Some(timeout) = parts.extensions.get::<RequestTimeout>() {
            request = request.timeout(timeout.0);
        }
        async move {
            // Randori's request bodies are small (GraphQL, JSON): a streamed
            // one is read whole before sending.
            let request = request.body(match body.0 {
                Inner::Empty => reqwest::Body::default(),
                Inner::Bytes(cursor) => cursor.into_inner().into(),
                Inner::AsyncReader(mut reader) => {
                    let mut bytes = Vec::new();
                    reader.read_to_end(&mut bytes).await?;
                    bytes.into()
                }
            });
            // `send` sets the timeout's timer as it is called: on the runtime.
            let sent = runtime().spawn(async move { request.send().await });
            // Dropping the request (a closed view) cancels it on the runtime.
            let abort = sent.abort_handle();
            let _cancel = Cancel(abort);
            let mut response = sent
                .await
                .context("HTTP request task")?
                .map_err(reqwest::Error::without_url)?;

            let mut builder = http::Response::builder()
                .status(response.status().as_u16())
                .version(response.version());
            if let Some(headers) = builder.headers_mut() {
                *headers = std::mem::take(response.headers_mut());
            }
            // reqwest reads the body with Tokio's timers and I/O, which panic
            // off the runtime ("no reactor running"), and GPUI's executors are
            // not one: the body is read on the runtime and its chunks are
            // handed over. Once the reader is dropped (`within` gives up on a
            // GitHub request) the reading stops, even while the server sends
            // nothing, and the connection goes with it.
            let (chunks, mut received) = tokio::sync::mpsc::channel(4);
            runtime().spawn(async move {
                loop {
                    let chunk = {
                        let closed = std::pin::pin!(chunks.closed());
                        let next = std::pin::pin!(response.chunk());
                        match futures::future::select(closed, next).await {
                            Either::Left(_) => return,
                            Either::Right((chunk, _)) => chunk,
                        }
                    };
                    let chunk = match chunk {
                        Ok(Some(chunk)) => Ok(chunk),
                        Ok(None) => return,
                        Err(err) => Err(std::io::Error::other(err.without_url())),
                    };
                    let failed = chunk.is_err();
                    if chunks.send(chunk).await.is_err() || failed {
                        return;
                    }
                }
            });
            let received = futures::stream::poll_fn(move |cx| received.poll_recv(cx));
            Ok(builder.body(AsyncBody::from_reader(received.into_async_read()))?)
        }
        .boxed()
    }
}

struct Cancel(tokio::task::AbortHandle);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    use super::*;

    /// Serves `responses` in order, one per connection, and returns the base URL.
    fn serve(responses: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        url
    }

    fn read(client: &ReqwestClient, url: &str, follow: bool) -> (u16, String) {
        futures::executor::block_on(async {
            let mut response = client.get(url, AsyncBody::empty(), follow).await.unwrap();
            let mut body = String::new();
            response.body_mut().read_to_string(&mut body).await.unwrap();
            (response.status().as_u16(), body)
        })
    }

    #[test]
    fn a_response_body_is_read_off_the_runtime() {
        let url = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".into(),
        ]);
        let client = ReqwestClient::new("Randori/test").unwrap();
        assert_eq!(read(&client, &url, true), (200, "hello".into()));
    }

    /// A timed request's body sets Tokio timers as it is read, which panics
    /// off the runtime ("no reactor running").
    #[test]
    fn a_timed_response_body_is_read_off_the_runtime() {
        let url = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".into(),
        ]);
        let client = ReqwestClient::new("Randori/test").unwrap();
        let request = http::Request::get(&url)
            .extension(RequestTimeout(Duration::from_secs(5)))
            .body(AsyncBody::empty())
            .unwrap();
        let body = futures::executor::block_on(async {
            let mut response = client.send(request).await.unwrap();
            let mut body = String::new();
            response.body_mut().read_to_string(&mut body).await.unwrap();
            body
        });
        assert_eq!(body, "hello");
    }

    /// A server that stops halfway through a body: once the reader is
    /// dropped, the client closes the connection instead of waiting on it.
    #[test]
    fn a_dropped_body_closes_a_stalled_connection() {
        use std::io::Read as _;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (closed, closes) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello")
                .unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // 0: the client closed the connection; an error: it timed out
            let _ = closed.send(matches!(stream.read(&mut [0; 1]), Ok(0)));
        });
        let client = ReqwestClient::new("Randori/test").unwrap();
        futures::executor::block_on(async {
            let mut response = client.get(&url, AsyncBody::empty(), true).await.unwrap();
            let mut start = [0; 5];
            response.body_mut().read_exact(&mut start).await.unwrap();
            assert_eq!(&start, b"hello");
        });
        assert!(
            closes.recv().unwrap(),
            "the stalled connection was kept open"
        );
    }

    #[test]
    fn a_redirect_is_followed_only_when_asked() {
        const MOVED: &str = "HTTP/1.1 302 Found\r\nLocation: /there\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let client = ReqwestClient::new("Randori/test").unwrap();

        let url = serve(vec![
            MOVED.into(),
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into(),
        ]);
        assert_eq!(read(&client, &url, true), (200, "ok".into()));

        let url = serve(vec![MOVED.into()]);
        assert_eq!(read(&client, &url, false).0, 302);
    }
}
