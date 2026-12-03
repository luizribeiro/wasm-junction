use http::uri::PathAndQuery;
use http_body::Body;
use http_body_util::BodyExt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, Sleep};
use wasm_junction_core::WasiHttpSettings;
use wasmtime_wasi::runtime::{AbortOnDropJoinHandle, spawn};
use wasmtime_wasi_http::{Error, RequestOptions, WasiBody, WasiHttpHooks};

use super::http_connect::{connect, response_error};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct HttpHooks {
    settings: Arc<WasiHttpSettings>,
}

impl HttpHooks {
    pub(crate) const fn new(settings: Arc<WasiHttpSettings>) -> Self {
        Self { settings }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Timeouts {
    connect: Duration,
    first_byte: Duration,
    between_bytes: Duration,
}

impl Timeouts {
    fn new(options: Option<RequestOptions>, ceiling: Option<Duration>) -> Self {
        let options = options.unwrap_or_default();
        let unset = ceiling.unwrap_or(DEFAULT_TIMEOUT);
        let cap = ceiling.unwrap_or(Duration::MAX);
        let effective = |requested: Option<Duration>| requested.unwrap_or(unset).min(cap);
        Self {
            connect: effective(options.connect_timeout),
            first_byte: effective(options.first_byte_timeout),
            between_bytes: effective(options.between_bytes_timeout),
        }
    }
}

/// Drops the scheme and authority, which belong on the wire only when addressing a proxy.
fn in_origin_form<B>(mut request: http::Request<B>) -> http::Request<B> {
    let path = request
        .uri()
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    *request.uri_mut() = http::Uri::from(path);
    request
}

impl WasiHttpHooks for HttpHooks {
    fn send_request(
        &mut self,
        request: http::Request<WasiBody>,
        options: Option<RequestOptions>,
        _body_result: Box<dyn Future<Output = Result<(), Error>> + Send>,
    ) -> Box<
        dyn Future<
                Output = Result<
                    (
                        http::Response<WasiBody>,
                        Box<dyn Future<Output = Result<(), Error>> + Send>,
                    ),
                    Error,
                >,
            > + Send,
    > {
        let settings = self.settings.clone();
        Box::new(async move {
            let timeouts = Timeouts::new(options, settings.request_timeout_ceiling());
            let (request, request_result) = RequestBody::wrap(request);
            let (mut sender, io) =
                tokio::time::timeout(timeouts.connect, connect(request.uri(), &settings))
                    .await
                    .map_err(|_| Error::ConnectionTimeout)??;
            let (connection, connection_result) = ConnectionTask::spawn(io);
            let response = tokio::time::timeout(
                timeouts.first_byte,
                sender.send_request(in_origin_form(request)),
            )
            .await
            .map_err(|_| Error::ConnectionReadTimeout)?
            .map_err(Error::from)?;
            let response = response.map(|body| {
                ConnectionBody::new(
                    body.map_err(response_error).boxed_unsync(),
                    connection.clone(),
                    connection_result,
                    timeouts.between_bytes,
                )
                .boxed_unsync()
            });
            Ok((
                response,
                Box::new(async move {
                    let _connection = connection;
                    match request_result.await {
                        Ok(true) => Ok(()),
                        Ok(false) | Err(_) => Err(Error::ConnectionTerminated),
                    }
                }) as Box<dyn Future<Output = _> + Send>,
            ))
        })
    }
}

// wasmtime-wasi-http's `default_send_request` resolves a Preview 3 request's `transmit` future
// only when the whole connection is done, so a guest awaiting it before reading a stalled response
// body hangs and the between-bytes timeout never fires. This body resolves it as soon as the
// request body has been fully sent.
// TODO: drop this once wasmtime-wasi-http resolves `transmit` when the request is sent
// (https://github.com/bytecodealliance/wasmtime/issues/15495) and we use its sender again
// (https://github.com/bytecodealliance/wasmtime/issues/8748).
struct RequestBody {
    body: WasiBody,
    result: Option<oneshot::Sender<bool>>,
}

impl RequestBody {
    fn wrap(request: http::Request<WasiBody>) -> (http::Request<Self>, oneshot::Receiver<bool>) {
        // Hyper does not poll unknown-length bodies for these methods unless framing opts in.
        let implicit_empty = matches!(
            *request.method(),
            http::Method::GET | http::Method::HEAD | http::Method::CONNECT
        ) && !request.headers().contains_key(http::header::CONTENT_LENGTH)
            && !request
                .headers()
                .contains_key(http::header::TRANSFER_ENCODING);
        let (parts, body) = request.into_parts();
        let (result, receiver) = oneshot::channel();
        let mut body = Self {
            body,
            result: Some(result),
        };
        if implicit_empty || body.body.is_end_stream() || body.body.size_hint().exact() == Some(0) {
            body.finish(true);
        }
        (http::Request::from_parts(parts, body), receiver)
    }

    fn finish(&mut self, sent: bool) {
        if let Some(result) = self.result.take() {
            _ = result.send(sent);
        }
    }
}

impl Body for RequestBody {
    type Data = <WasiBody as Body>::Data;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(context);
        if matches!(frame, Poll::Ready(None))
            || matches!(frame, Poll::Ready(Some(Ok(_)))) && self.body.is_end_stream()
        {
            self.finish(true);
        } else if matches!(frame, Poll::Ready(Some(Err(_)))) {
            self.finish(false);
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

impl Drop for RequestBody {
    fn drop(&mut self) {
        self.finish(false);
    }
}

struct ConnectionTask {
    _handle: AbortOnDropJoinHandle<()>,
}

impl ConnectionTask {
    fn spawn(
        io: impl Future<Output = Result<(), Error>> + Send + 'static,
    ) -> (Arc<Self>, oneshot::Receiver<Result<(), Error>>) {
        let (result, receiver) = oneshot::channel();
        let handle = spawn(async move {
            _ = result.send(io.await);
        });
        (Arc::new(Self { _handle: handle }), receiver)
    }
}

struct ConnectionBody {
    body: WasiBody,
    _connection: Arc<ConnectionTask>,
    result: Option<oneshot::Receiver<Result<(), Error>>>,
    between_bytes: Duration,
    idle_deadline: Pin<Box<Sleep>>,
}

impl ConnectionBody {
    fn new(
        body: WasiBody,
        connection: Arc<ConnectionTask>,
        result: oneshot::Receiver<Result<(), Error>>,
        between_bytes: Duration,
    ) -> Self {
        Self {
            body,
            _connection: connection,
            result: Some(result),
            between_bytes,
            idle_deadline: Box::pin(tokio::time::sleep(between_bytes)),
        }
    }

    fn poll_body(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<<WasiBody as Body>::Data>, Error>>> {
        match Pin::new(&mut self.body).poll_frame(context) {
            Poll::Pending => {
                ready!(self.idle_deadline.as_mut().poll(context));
                Poll::Ready(Some(Err(Error::ConnectionReadTimeout)))
            }
            Poll::Ready(Some(Ok(frame))) => {
                // Past the clock's range, the current deadline is just as unreachable.
                if let Some(deadline) = Instant::now().checked_add(self.between_bytes) {
                    self.idle_deadline.as_mut().reset(deadline);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(finished) => Poll::Ready(finished),
        }
    }
}

impl Body for ConnectionBody {
    type Data = <WasiBody as Body>::Data;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if let Some(receiver) = self.result.as_mut()
            && let Poll::Ready(result) = Pin::new(receiver).poll(context)
        {
            self.result = None;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Poll::Ready(Some(Err(error))),
                Err(_) => return Poll::Ready(Some(Err(Error::ConnectionTerminated))),
            }
        }
        self.poll_body(context)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnectionBody, ConnectionTask, DEFAULT_TIMEOUT, Timeouts};
    use http_body_util::{BodyExt, Empty};
    use std::convert::Infallible;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use wasmtime_wasi_http::{Error, RequestOptions, WasiBody};

    const IDLE: Duration = Duration::from_secs(60);
    const MINUTE: Duration = Duration::from_mins(1);
    const HOUR: Duration = Duration::from_hours(1);

    fn empty_body() -> WasiBody {
        Empty::new()
            .map_err(|error: Infallible| match error {})
            .boxed_unsync()
    }

    struct PendingBody;

    impl http_body::Body for PendingBody {
        type Data = <WasiBody as http_body::Body>::Data;
        type Error = Error;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Pending
        }
    }

    #[test]
    fn connection_driver_waits_for_all_owners() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_sender, accepted) = mpsc::channel();
        let (closed_sender, closed) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            accepted_sender.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).unwrap(), 0);
            closed_sender.send(()).unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let (connection, result) = ConnectionTask::spawn(async move {
                let stream = tokio::net::TcpStream::connect(address)
                    .await
                    .map_err(Error::Connect)?;
                std::future::pending::<()>().await;
                drop(stream);
                Ok(())
            });
            let completion = connection.clone();
            let body = ConnectionBody::new(empty_body(), connection, result, IDLE);
            while accepted.try_recv().is_err() {
                tokio::task::yield_now().await;
            }
            drop(body);
            assert!(matches!(
                closed.recv_timeout(Duration::from_millis(500)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            drop(completion);
            tokio::task::yield_now().await;
        });

        closed.recv_timeout(Duration::from_secs(5)).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn connection_driver_error_reaches_the_body() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(async {
            let (connection, result) =
                ConnectionTask::spawn(async { Err(Error::ConnectionTimeout) });
            let mut body =
                ConnectionBody::new(PendingBody.boxed_unsync(), connection, result, IDLE);
            body.frame().await.unwrap().unwrap_err()
        });

        assert!(matches!(error, Error::ConnectionTimeout));
    }

    #[test]
    fn stalled_response_body_times_out_between_bytes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let error = runtime.block_on(async {
            let (connection, result) = ConnectionTask::spawn(std::future::pending());
            let mut body = ConnectionBody::new(
                PendingBody.boxed_unsync(),
                connection,
                result,
                Duration::from_millis(20),
            );
            body.frame().await.unwrap().unwrap_err()
        });

        assert!(matches!(error, Error::ConnectionReadTimeout));
    }

    fn uniform(timeout: Duration) -> Timeouts {
        Timeouts {
            connect: timeout,
            first_byte: timeout,
            between_bytes: timeout,
        }
    }

    fn guest_options(timeout: Duration) -> RequestOptions {
        RequestOptions {
            connect_timeout: Some(timeout),
            first_byte_timeout: Some(timeout),
            between_bytes_timeout: Some(timeout),
        }
    }

    #[test]
    fn without_a_ceiling_guest_timeouts_apply_and_unset_ones_use_the_default() {
        assert_eq!(Timeouts::new(None, None), uniform(DEFAULT_TIMEOUT));
        assert_eq!(
            Timeouts::new(Some(guest_options(HOUR)), None),
            uniform(HOUR)
        );
    }

    #[test]
    fn a_ceiling_clamps_longer_guest_timeouts_and_keeps_shorter_ones() {
        let options = Some(RequestOptions {
            connect_timeout: Some(Duration::from_secs(5)),
            first_byte_timeout: Some(HOUR),
            between_bytes_timeout: None,
        });

        assert_eq!(
            Timeouts::new(options, Some(MINUTE)),
            Timeouts {
                connect: Duration::from_secs(5),
                first_byte: MINUTE,
                between_bytes: MINUTE,
            }
        );
    }

    #[test]
    fn a_ceiling_replaces_the_default_for_unset_timeouts() {
        assert_eq!(Timeouts::new(None, Some(MINUTE)), uniform(MINUTE));
        let day = Duration::from_hours(24);
        assert_eq!(Timeouts::new(None, Some(day)), uniform(day));
    }

    #[test]
    fn a_zero_ceiling_clamps_every_timeout_to_zero() {
        assert_eq!(
            Timeouts::new(Some(guest_options(MINUTE)), Some(Duration::ZERO)),
            uniform(Duration::ZERO)
        );
        assert_eq!(
            Timeouts::new(None, Some(Duration::ZERO)),
            uniform(Duration::ZERO)
        );
    }
}
