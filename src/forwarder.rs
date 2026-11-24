use std::future::Future;
use std::time::Duration;

use anyhow::{anyhow, bail};
use axum::http::Uri;
use futures_util::{SinkExt, Stream, StreamExt};
use rand::Rng;
use tokio::net::TcpStream;
use tokio::time;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{ClientRequestBuilder, Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use crate::alis;
use crate::api;
use crate::notifier::Notifier;
use crate::stream::{Event, Subscriber};

const PING_INTERVAL: Duration = Duration::from_secs(15);
const PING_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const STABLE_AFTER: Duration = Duration::from_secs(3);
const RECONNECT_DELAY_BASE_MS: u64 = 500;
const RECONNECT_DELAY_CAP_MS: u64 = 10_000;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn forward<N, W, F>(
    mut url: url::Url,
    resume_request: Option<api::StreamResumeRequest>,
    subscriber: Subscriber,
    notifier: N,
    shutdown_token: CancellationToken,
    mut wait: W,
) -> anyhow::Result<()>
where
    N: Notifier,
    W: FnMut(Duration) -> F + Send,
    F: Future<Output = ()> + Send,
{
    info!("forwarding to {url}");
    let mut status = ConnectionStatus::new(notifier);
    let mut pending_resume = None::<&api::StreamResumeRequest>;

    loop {
        if let Some(request) = pending_resume {
            tokio::select! {
                biased;

                _ = shutdown_token.cancelled() => return Ok(()),

                result = request.send() => match result {
                    Ok(api::ResumeOutcome::Resumed(producer_url)) => url = producer_url,

                    Ok(api::ResumeOutcome::Rejected(message)) => {
                        status.stopped(&message).await;

                        return Ok(());
                    }

                    Err(error) => {
                        let delay = status.failed(error).await;

                        tokio::select! {
                            _ = shutdown_token.cancelled() => return Ok(()),
                            _ = wait(delay) => (),
                        }

                        continue;
                    }
                }
            }
        }

        pending_resume = None;

        // Subscribe before connecting so we can drain buffered events even if
        // the session ends during the handshake.
        let events = subscriber.subscribe().await?;

        let error = match forward_once(&url, events, &mut status).await {
            Ok(AttemptOutcome::StreamOffline) if resume_request.is_some() => {
                pending_resume = resume_request.as_ref();

                anyhow!("stream is offline or missing")
            }

            Ok(outcome) => {
                if let Some(message) = outcome.stop_message() {
                    status.stopped(message).await;
                }

                return Ok(());
            }

            Err(error) => error,
        };

        let delay = status.failed(error).await;

        tokio::select! {
            _ = shutdown_token.cancelled() => return Ok(()),
            _ = wait(delay) => (),
        }
    }
}

async fn forward_once(
    url: &url::Url,
    events: impl Stream<Item = Result<Event, BroadcastStreamRecvError>> + Unpin,
    status: &mut ConnectionStatus<impl Notifier>,
) -> AttemptResult {
    let request = build_request(url)?;

    let ws = match tokio_tungstenite::connect_async_with_config(request, None, true).await {
        Ok((ws, _)) => ws,

        Err(Error::Protocol(ProtocolError::SecWebSocketSubProtocolError(_))) => {
            return Ok(AttemptOutcome::SubprotocolNegotiationFailed);
        }

        Err(Error::Http(response)) if response.status() == 400 => {
            return Ok(AttemptOutcome::IncompatibleProtocol);
        }

        Err(error) => return Err(error.into()),
    };

    info!("connected to the endpoint");
    let forwarding = pump(ws, events);
    tokio::pin!(forwarding);

    tokio::select! {
        result = &mut forwarding => return result,
        _ = time::sleep(STABLE_AFTER) => (),
    }

    status.stable().await;

    forwarding.await
}

fn build_request(url: &url::Url) -> anyhow::Result<ClientRequestBuilder> {
    let uri: Uri = url.to_string().parse()?;

    Ok(ClientRequestBuilder::new(uri)
        .with_sub_protocol("v1.alis")
        .with_header("user-agent", api::build_user_agent()))
}

async fn pump(
    mut ws: Socket,
    events: impl Stream<Item = Result<Event, BroadcastStreamRecvError>> + Unpin,
) -> AttemptResult {
    let mut frames = alis::stream(events);
    let mut pings = time::interval_at(time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    let mut awaiting_pong = false;
    let pong_timeout = time::sleep(PING_TIMEOUT);
    tokio::pin!(pong_timeout);

    loop {
        tokio::select! {
            frame = frames.next() => {
                match frame {
                    Some(frame) => send(&mut ws, Message::binary(frame?)).await?,

                    None => {
                        send(&mut ws, close_message()).await?;

                        return Ok(AttemptOutcome::SessionEnded);
                    }
                }
            }

            message = ws.next() => {
                match message {
                    Some(Ok(Message::Close(frame))) => {
                        return handle_close_frame(frame);
                    }

                    Some(Ok(Message::Pong(_))) => awaiting_pong = false,
                    Some(Ok(Message::Ping(_))) => (),
                    Some(Ok(other)) => debug!("unexpected message from the server: {other:?}"),
                    Some(Err(error)) => return Err(error.into()),
                    None => bail!("WebSocket ended without a close frame"),
                }
            }

            _ = pings.tick(), if !awaiting_pong => {
                send(&mut ws, Message::Ping(Default::default())).await?;
                pong_timeout.as_mut().reset(time::Instant::now() + PING_TIMEOUT);
                awaiting_pong = true;
            }

            _ = &mut pong_timeout, if awaiting_pong => bail!("ping timeout"),
        }
    }
}

async fn send(ws: &mut Socket, message: Message) -> anyhow::Result<()> {
    time::timeout(SEND_TIMEOUT, ws.send(message))
        .await
        .map_err(|_| anyhow!("send timeout"))??;

    Ok(())
}

fn handle_close_frame(frame: Option<CloseFrame>) -> AttemptResult {
    match frame {
        Some(CloseFrame { code, reason }) => {
            info!("server closed the connection ({code} [{reason}])");

            match code {
                CloseCode::Library(4040) => Ok(AttemptOutcome::StreamOffline),
                CloseCode::Library(code) if code < 4100 => Ok(AttemptOutcome::HaltedByServer),
                code => bail!("unexpected close code ({code})"),
            }
        }

        None => {
            info!("close reason: none");
            Ok(AttemptOutcome::HaltedByServer)
        }
    }
}

fn exponential_delay(attempt: usize) -> u64 {
    let mut rng = rand::rng();
    let attempt = attempt.min(10);
    let exp = (RECONNECT_DELAY_BASE_MS * 2_u64.pow(attempt as u32)).min(RECONNECT_DELAY_CAP_MS);

    rng.random_range((exp / 2)..exp)
}

fn close_message() -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "ended".into(),
    }))
}

type AttemptResult = anyhow::Result<AttemptOutcome>;

enum AttemptOutcome {
    SessionEnded,
    HaltedByServer,
    StreamOffline,
    SubprotocolNegotiationFailed,
    IncompatibleProtocol,
}

impl AttemptOutcome {
    fn stop_message(self) -> Option<&'static str> {
        match self {
            Self::SessionEnded => None,
            Self::HaltedByServer | Self::StreamOffline => Some("Stream halted by the server"),

            Self::SubprotocolNegotiationFailed => {
                Some("The server version is too old, forwarding failed")
            }

            Self::IncompatibleProtocol => {
                Some("CLI not compatible with the server, forwarding failed")
            }
        }
    }
}

struct ConnectionStatus<N> {
    notifier: N,
    ever_stable: bool,
    failures: usize,
}

impl<N: Notifier> ConnectionStatus<N> {
    fn new(notifier: N) -> Self {
        Self {
            notifier,
            ever_stable: false,
            failures: 0,
        }
    }

    async fn stable(&mut self) {
        if self.failures > 0 {
            let message = if self.ever_stable {
                "Reconnected to the server"
            } else {
                "Connected to the server"
            };

            self.notify(message).await;
        }

        self.ever_stable = true;
        self.failures = 0;
    }

    async fn failed(&mut self, error: anyhow::Error) -> Duration {
        error!("connection error: {error}");

        if self.failures == 0 {
            let message = if self.ever_stable {
                "Disconnected from the server, reconnecting..."
            } else {
                "Cannot connect to the server, retrying..."
            };

            self.notify(message).await;
        }

        let delay = Duration::from_millis(exponential_delay(self.failures));
        self.failures = self.failures.saturating_add(1);
        info!("reconnecting in {} ms", delay.as_millis());

        delay
    }

    async fn stopped(&mut self, message: &str) {
        self.notify(message).await;
    }

    async fn notify(&mut self, message: &str) {
        let _ = self.notifier.notify(message.to_owned()).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::SystemTime;

    use axum::body::Bytes;
    use axum::http::StatusCode;
    use axum::{routing, Router};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    use super::*;
    use crate::notifier::NullNotifier;
    use crate::session::{self, Metadata, Output, TermInfo};
    use crate::tty::TtySize;

    #[test]
    fn forwards_final_events_when_session_ends_during_handshake() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            time::timeout(Duration::from_secs(5), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

                let url = format!("ws://{}", listener.local_addr().unwrap())
                    .parse()
                    .unwrap();

                let stream = crate::stream::Stream::new();
                let subscriber = stream.subscriber();
                let mut live = stream.start(&metadata()).await.unwrap();
                let mut monitor = subscriber.subscribe().await.unwrap();
                let shutdown = CancellationToken::new();

                let task = tokio::spawn(forward(
                    url,
                    None,
                    subscriber,
                    NullNotifier,
                    shutdown.clone(),
                    time::sleep,
                ));

                let (tcp, _) = listener.accept().await.unwrap();

                live.event(session::Event::Output(
                    Duration::from_secs(1),
                    "hello".into(),
                ))
                .await
                .unwrap();

                drop(live);
                shutdown.cancel();

                // Wait for the local stream to finish before completing the handshake.
                while let Some(event) = monitor.next().await {
                    event.unwrap();
                }

                let mut ws = accept_alis(tcp).await;

                for (name, prefix) in [
                    ("ALiS header", b"ALiS\x01".as_slice()),
                    ("init", &[0x01]),
                    ("output", b"o"),
                    ("EOT", &[0x04]),
                ] {
                    match ws.next().await {
                        Some(Ok(Message::Binary(bytes))) => {
                            assert!(bytes.starts_with(prefix), "expected {name}, got {bytes:?}");
                        }

                        other => panic!("expected {name} frame, got {other:?}"),
                    }
                }

                assert_eq!(ws.next().await.unwrap().unwrap(), close_message());
                task.await.unwrap().unwrap();
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn readmits_the_same_run_after_offline_and_stops_when_superseded() {
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(async {
            time::timeout(Duration::from_secs(5), async {
                let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let second = TcpListener::bind("127.0.0.1:0").await.unwrap();

                let server_url = format!("http://{}", api.local_addr().unwrap())
                    .parse()
                    .unwrap();

                let url = format!("ws://{}/?run_token=run", first.local_addr().unwrap())
                    .parse()
                    .unwrap();

                let resumed_url = format!("ws://{}/?run_token=run", second.local_addr().unwrap());
                let requests = Arc::new(AtomicUsize::new(0));

                let route = {
                    let requests = requests.clone();

                    routing::patch(move |body: Bytes| {
                        let requests = requests.clone();
                        let resumed_url = resumed_url.clone();

                        async move {
                            assert_eq!(
                                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                                serde_json::json!({"live": true, "run_token": "run"})
                            );

                            let (status, body) = match requests.fetch_add(1, Ordering::Relaxed) {
                                0 => (
                                    StatusCode::UNPROCESSABLE_ENTITY,
                                    serde_json::json!({"type": "live_stream_limit_reached"}),
                                ),

                                1 => (
                                    StatusCode::OK,
                                    serde_json::json!({
                                        "id": 42,
                                        "url": "http://example.com/view",
                                        "ws_producer_url": resumed_url,
                                        "run_token": "run",
                                    }),
                                ),

                                2 => (
                                    StatusCode::CONFLICT,
                                    serde_json::json!({"type": "run_superseded"}),
                                ),

                                _ => panic!("unexpected resume attempt"),
                            };

                            (status, body.to_string())
                        }
                    })
                };

                let server = tokio::spawn(async move {
                    axum::serve(api, Router::new().route("/api/v1/streams/42", route))
                        .await
                        .unwrap();
                });

                let stream = crate::stream::Stream::new();
                let subscriber = stream.subscriber();
                let _live = stream.start(&metadata()).await.unwrap();

                let resume_request =
                    api::StreamResumeRequest::new(&server_url, "install-id", 42, "run".into());

                let task = tokio::spawn(forward(
                    url,
                    Some(resume_request),
                    subscriber,
                    NullNotifier,
                    CancellationToken::new(),
                    |_| std::future::ready(()),
                ));

                let mut ws = accept_alis(first.accept().await.unwrap().0).await;
                assert_eq!(requests.load(Ordering::Relaxed), 0);
                send_close(&mut ws, 1012).await;

                let mut ws = accept_alis(first.accept().await.unwrap().0).await;
                assert_eq!(requests.load(Ordering::Relaxed), 0);
                send_close(&mut ws, 4040).await;

                let mut ws = accept_alis(second.accept().await.unwrap().0).await;
                assert_eq!(requests.load(Ordering::Relaxed), 2);
                send_close(&mut ws, 1012).await;

                let mut ws = accept_alis(second.accept().await.unwrap().0).await;
                assert_eq!(requests.load(Ordering::Relaxed), 2);
                send_close(&mut ws, 4040).await;

                task.await.unwrap().unwrap();
                assert_eq!(requests.load(Ordering::Relaxed), 3);
                server.abort();
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn distinguishes_offline_from_terminal_rejection() {
        let close = |code| {
            Some(CloseFrame {
                code: CloseCode::Library(code),
                reason: "".into(),
            })
        };

        assert!(matches!(
            handle_close_frame(close(4040)),
            Ok(AttemptOutcome::StreamOffline)
        ));

        assert!(matches!(
            handle_close_frame(close(4002)),
            Ok(AttemptOutcome::HaltedByServer)
        ));
    }

    async fn send_close(ws: &mut WebSocketStream<TcpStream>, code: u16) {
        assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));

        ws.send(Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "".into(),
        })))
        .await
        .unwrap();
    }

    fn metadata() -> Metadata {
        Metadata {
            time: SystemTime::now(),
            term: TermInfo {
                type_: None,
                version: None,
                size: TtySize(80, 24),
                theme: None,
            },
            idle_time_limit: None,
            command: None,
            title: None,
            env: HashMap::new(),
        }
    }

    // Tungstenite fixes the callback's error type.
    #[allow(clippy::result_large_err)]
    async fn accept_alis(tcp: TcpStream) -> WebSocketStream<TcpStream> {
        tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut response: Response| {
            response
                .headers_mut()
                .insert("sec-websocket-protocol", "v1.alis".parse().unwrap());

            Ok(response)
        })
        .await
        .unwrap()
    }

    #[test]
    fn exponential_delay_is_within_equal_jitter_bounds() {
        for _ in 0..1000 {
            let delay = exponential_delay(0);
            assert!(delay >= 250, "delay {delay} below lower bound 250");
            assert!(delay < 500, "delay {delay} above upper bound 499");
        }

        for _ in 0..1000 {
            let delay = exponential_delay(1);
            assert!(delay >= 500, "delay {delay} below lower bound 500");
            assert!(delay < 1000, "delay {delay} above upper bound 999");
        }

        for _ in 0..1000 {
            let delay = exponential_delay(4);
            assert!(delay >= 4000, "delay {delay} below lower bound 4000");
            assert!(delay < 8000, "delay {delay} above upper bound 7999");
        }

        for _ in 0..1000 {
            let delay = exponential_delay(5);
            assert!(delay >= 5000, "delay {delay} below lower bound 5000");
            assert!(delay < 10000, "delay {delay} above upper bound 9999");
        }

        for _ in 0..1000 {
            let delay = exponential_delay(10);
            assert!(delay >= 5000, "delay {delay} below lower bound 5000");
            assert!(delay < 10000, "delay {delay} above upper bound 9999");
        }

        for _ in 0..1000 {
            let delay = exponential_delay(100);
            assert!(delay >= 5000, "delay {delay} below lower bound 5000");
            assert!(delay < 10000, "delay {delay} above upper bound 9999");
        }
    }
}
